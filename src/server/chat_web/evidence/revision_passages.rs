//! The active revision run's cumulative allowance for source text.
use crate::server::web_index::Passage;
use serde_json::{json, Value};

#[derive(Clone, Debug, Default)]
pub(in crate::server::chat_web) struct RevisionPassages {
    // A passage ID binds its URL, content hash and byte range. A cache change
    // invalidates the old receipt, but cannot refund evidence the model saw.
    spans: Vec<(String, String)>,
}

impl RevisionPassages {
    /// Charge complete, fitted source passages before constructing any downstream
    /// tool, digest or synthesis message. Re-reading an admitted span is free.
    pub(in crate::server::chat_web) fn deliver(&mut self, result: &mut Value, selected: Vec<Passage>) -> Vec<Passage> {
        const PER_RECORD: usize = 3;
        const PER_RUN: usize = 6;
        let mut fitted = result["text"].as_str().unwrap_or("");
        let mut admitted = Vec::new();
        for p in selected {
            let Some(rest) = fitted.strip_prefix(&p.text) else {
                break;
            };
            fitted = rest.strip_prefix("\n\n").unwrap_or("");

            if !self.spans.iter().any(|(url, id)| url == &p.url && id == &p.id) {
                if self.spans.len() >= PER_RUN
                    || self.spans.iter().filter(|(url, _)| url == &p.url).count() >= PER_RECORD
                {
                    continue;
                }
                self.spans.push((p.url.clone(), p.id.clone()));
            }
            admitted.push(p);
        }
        // fit_result can cut inside a span. Rebuild both text and receipts
        // from the same whole spans so the model cannot see an uncharged prefix.
        result["text"] = json!(admitted
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n"));
        if admitted.is_empty() {
            result["notice"] = json!("No complete passage fits the remaining evidence limits.");
        }
        set_receipts(result, &admitted);
        admitted
    }
}

pub(super) fn set_receipts(result: &mut Value, selected: &[Passage]) {
    result["receipts"] = json!(selected
        .iter()
        .map(|p| json!({"id":p.id,"start":p.start,"end":p.end}))
        .collect::<Vec<_>>());
}
