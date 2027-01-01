//! Completion admission for a bounded, typed publication-correction run.
use std::sync::Mutex;

pub(crate) struct Budget {
    remaining: Mutex<u64>,
    synthesis: u64,
}

impl Budget {
    pub(crate) fn new(total: u64, reply_cap: u64) -> Self {
        // Leave half the finite allowance for the tools-off planner and cited reply.
        // Large runs need never reserve more than the configured reply can use.
        Self {
            remaining: Mutex::new(total),
            synthesis: total.div_ceil(2).min(reply_cap),
        }
    }

    pub(crate) fn remaining(&self) -> u64 {
        *self.remaining.lock().unwrap()
    }

    pub(crate) fn collection_spent(&self) -> bool {
        self.remaining() <= self.synthesis
    }

    fn take(&self, requested: u64, collecting: bool) -> u64 {
        let mut remaining = self.remaining.lock().unwrap();
        let available = remaining.saturating_sub(if collecting { self.synthesis } else { 0 });
        let grant = requested.min(available);
        *remaining -= grant;
        grant
    }

    fn settle(&self, grant: u64, used: Option<u64>) -> bool {
        let mut remaining = self.remaining.lock().unwrap();
        match used {
            Some(n) if n > grant => {
                *remaining = 0;
                false
            }
            Some(n) => {
                *remaining += grant - n;
                true
            }
            // A failed, cancelled or unmetered generation keeps its whole grant.
            None => true,
        }
    }
}

impl Budget {
    /// Each admitted request is sent exactly once. A hidden client retry could
    /// spend the same grant twice, including after cancellation or a lost reply.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::server) async fn send(
        &self,
        client: &crate::llm::openai_chat::ChatClient,
        system: &str,
        messages: &[serde_json::Value],
        model: &str,
        sampling: crate::llm::openai_chat::TurnSampling,
        tools: &[serde_json::Value],
        collecting: bool,
        json: bool,
    ) -> crate::common::errors::Result<serde_json::Value> {
        self.send_inner(client, system, messages, model, sampling, tools, collecting, json, None)
            .await
    }

    /// [`send`] for a compaction summary, so an Ollama client forces thinking off.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::server) async fn send_summary(
        &self,
        client: &crate::llm::openai_chat::ChatClient,
        system: &str,
        messages: &[serde_json::Value],
        model: &str,
        sampling: crate::llm::openai_chat::TurnSampling,
        on_billed: &(dyn Fn() + Sync),
    ) -> crate::common::errors::Result<serde_json::Value> {
        self.send_inner(
            client,
            system,
            messages,
            model,
            sampling,
            &[],
            true,
            false,
            Some(on_billed),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_inner(
        &self,
        client: &crate::llm::openai_chat::ChatClient,
        system: &str,
        messages: &[serde_json::Value],
        model: &str,
        mut sampling: crate::llm::openai_chat::TurnSampling,
        tools: &[serde_json::Value],
        collecting: bool,
        json: bool,
        summary: Option<&(dyn Fn() + Sync)>,
    ) -> crate::common::errors::Result<serde_json::Value> {
        let grant = self.take(sampling.max_tokens, collecting);
        if grant == 0 {
            return Err(super::error(
                "WEB_REVISION_RESERVE",
                "collection ended at the revision completion reserve",
            ));
        }
        sampling.max_tokens = grant;
        let result = if let Some(on_billed) = summary {
            client
                .chat_once_summary(system, messages, model, sampling, on_billed)
                .await
        } else {
            client.chat_once(system, messages, model, sampling, tools, json).await
        };
        let used = match &result {
            Ok(v) => v["usage"]["completion_tokens"].as_u64(),
            Err(e) => e.details["completion_tokens"].as_u64(),
        };
        if !self.settle(grant, used) {
            // The reported overrun is real spend even though this response cannot be used.
            return Err(
                super::error("WEB_REVISION_USAGE", "provider exceeded the revision completion grant")
                    .detail("completion_tokens", serde_json::json!(used)),
            );
        }
        if tools.is_empty() {
            result
        } else {
            result.and_then(crate::llm::openai_chat::check_tool_reply)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhausted_alternate_answers_leave_the_planner_and_final_funded() {
        for (spent, request, allowed) in [(1166, 2930, 882), (1979, 2117, 69)] {
            let budget = Budget::new(4096, 4096);
            let first = budget.take(4096, true);
            assert!(budget.settle(first, Some(spent)));
            let intermediate = budget.take(request, true);
            assert_eq!(intermediate, allowed);
            assert!(budget.settle(intermediate, Some(allowed)));
            assert!(budget.collection_spent());
            assert_eq!(budget.take(1, true), 0);
            let planner = budget.take(512, false);
            assert!(budget.settle(planner, Some(512)));
            let final_call = budget.take(1536, false);
            assert_eq!(spent + allowed + planner + final_call, 4096);
        }
    }

    #[test]
    fn unknown_usage_keeps_the_grant_and_an_overrun_closes_the_budget() {
        let budget = Budget::new(7, 2);
        let grant = budget.take(6, true);
        assert_eq!(grant, 5);
        assert!(budget.settle(grant, None));
        assert_eq!(budget.take(10, false), 2);
        assert!(!budget.settle(2, Some(3)));
        assert_eq!(budget.remaining(), 0);
    }
}
