//! Explicit cloud chat for Grok and Claude. Local chat remains the default.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use std::path::PathBuf;

use crate::common::config::AppConfig;
use crate::common::errors::{HarnessError, Result};
use crate::llm::cloud_profile::{CloudProfile, DEFAULT_TIMEOUT_SEC};
use crate::llm::openai_chat::{ChatResult, LLM_ERROR_CODE};
use crate::llm::spend::{self, UsageTokens};
use crate::llm::MAX_RESPONSE_BYTES;

const GROK_ENDPOINT: &str = "https://api.x.ai/v1/responses";
const CLAUDE_ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
const ANTHROPIC_VERSION: &str = "2023-06-01";
#[cfg(feature = "test-support")]
const TEST_CLOUD_KEY: &str = "cgah-test-synthetic-cloud-key";

/// Pre-call estimate, never measured usage or a guaranteed invoice ceiling.
#[derive(Debug, serde::Serialize)]
pub struct SpendPrediction {
    pub provider: &'static str,
    pub model: String,
    pub input_tokens: u64,
    pub reserved_output_tokens: u64,
    pub estimate_source: &'static str,
    pub usd: Option<f64>,
    pub priced_as_of: &'static str,
    pub rates_stale: bool,
    pub max_usd_per_call: Option<f64>,
    pub budget_applies: bool,
    pub budget_exceeded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Provider {
    Grok,
    Claude,
}

impl Provider {
    fn name(self) -> &'static str {
        match self {
            Self::Grok => "grok",
            Self::Claude => "claude",
        }
    }

    fn key_env(self) -> &'static str {
        match self {
            Self::Grok => "GROK_API_KEY",
            Self::Claude => "ANTHROPIC_API_KEY",
        }
    }
}

struct ProviderConfig {
    provider: Provider,
    enabled: bool,
    model: String,
    api_key: String,
    endpoint: String,
    profile: CloudProfile,
    rate: crate::common::ratelimit::RateLimiter,
}

/// One explicitly selected paid provider. It is never selected as a fallback.
pub struct CloudChat {
    enabled: bool,
    max_usd_per_call: Option<f64>,
    budget_on_heuristic: bool,
    grok: ProviderConfig,
    claude: ProviderConfig,
    client: reqwest::Client,
    inflight: Mutex<BTreeMap<String, CancellationToken>>,
    spend_file: Option<PathBuf>,
    spend_retention: crate::common::bounded_log::Retention,
    #[cfg(feature = "test-support")]
    test_fixture: bool,
}

/// A cloud reply's spend row, already handed to the blocking pool. The task
/// finishes whether or not this is awaited.
#[must_use = "await `landed` once the reply's exchange write is queued"]
pub struct PendingSpend(Option<tokio::task::JoinHandle<()>>);

impl PendingSpend {
    /// Waits until the row is in the ledger.
    pub async fn landed(self) {
        if let Some(append) = self.0 {
            if append.await.is_err() {
                tracing::warn!("spend ledger append did not finish");
            }
        }
    }
}

impl std::fmt::Debug for CloudChat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudChat")
            .field("enabled", &self.enabled)
            .field("grok_model", &self.grok.model)
            .field("claude_model", &self.claude.model)
            .finish()
    }
}

fn err(message: impl Into<String>) -> HarnessError {
    HarnessError::new(LLM_ERROR_CODE, message)
}

fn provider_config(cfg: &AppConfig, provider: Provider, fallback_model: &str) -> Result<ProviderConfig> {
    let root = format!("models.cloud_chat.{}", provider.name());
    let enabled = cfg.flag_is_true(&format!("{root}.enabled"));
    let model = cfg.str_or(&format!("{root}.model"), fallback_model).trim().to_string();
    if enabled && model.is_empty() {
        return Err(HarnessError::config(format!(
            "{root}.model must be non-empty when enabled"
        )));
    }
    let profile = CloudProfile::from_config(cfg, provider.name())?;
    let rate = crate::common::ratelimit::RateLimiter::new(profile.rpm.unwrap_or(100_000) as usize, 60.0);
    Ok(ProviderConfig {
        provider,
        enabled,
        model,
        api_key: std::env::var(provider.key_env()).unwrap_or_default().trim().to_string(),
        endpoint: match provider {
            Provider::Grok => GROK_ENDPOINT,
            Provider::Claude => CLAUDE_ENDPOINT,
        }
        .into(),
        profile,
        rate,
    })
}

/// Test-support binaries can exercise the real cloud request path without paid
/// egress. Never accept a hostname, redirect, or operator credential here.
#[cfg(feature = "test-support")]
fn test_fixture_configs(
    mut grok: ProviderConfig,
    mut claude: ProviderConfig,
    base: &str,
) -> Result<(ProviderConfig, ProviderConfig)> {
    let invalid =
        || HarnessError::config("CGAH_TEST_CLOUD_BASE_URL requires a direct HTTP loopback origin with a nonzero port");
    let url = url::Url::parse(base).map_err(|_| invalid())?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if base.trim() != base
        || url.scheme() != "http"
        || !loopback
        || url.port().is_none_or(|port| port == 0)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    for config in [&mut grok, &mut claude] {
        if !config.api_key.is_empty() && config.api_key != TEST_CLOUD_KEY {
            return Err(HarnessError::config(
                "cloud fixtures require empty or synthetic provider credentials",
            ));
        }
        config.api_key = TEST_CLOUD_KEY.into();
        config.endpoint = format!(
            "{}{}",
            url.as_str(),
            match config.provider {
                Provider::Grok => "responses",
                Provider::Claude => "messages",
            }
        );
    }
    Ok((grok, claude))
}

impl CloudChat {
    pub fn from_config(cfg: &AppConfig) -> Result<Self> {
        let timeout_sec = cfg.f64_in("models.cloud_chat.timeout_sec", DEFAULT_TIMEOUT_SEC, 1.0..=720.0)?;
        let max_usd_per_call = match cfg.get("models.cloud_chat.max_usd_per_call") {
            None | Some(serde_yaml_ng::Value::Null) => None,
            Some(value) => Some(value.as_f64().filter(|n| n.is_finite() && *n > 0.0).ok_or_else(|| {
                HarnessError::config("models.cloud_chat.max_usd_per_call must be null or a finite positive number")
            })?),
        };
        let grok = provider_config(cfg, Provider::Grok, "grok-4.6")?;
        let claude = provider_config(cfg, Provider::Claude, "claude-sonnet-5")?;
        #[cfg(feature = "test-support")]
        let (grok, claude, test_fixture) = match std::env::var("CGAH_TEST_CLOUD_BASE_URL") {
            Ok(base) => {
                let (grok, claude) = test_fixture_configs(grok, claude, &base)?;
                (grok, claude, true)
            }
            Err(std::env::VarError::NotPresent) => (grok, claude, false),
            Err(_) => return Err(HarnessError::config("CGAH_TEST_CLOUD_BASE_URL must be valid UTF-8")),
        };
        Ok(Self {
            enabled: cfg.flag_is_true("models.cloud_chat.enabled"),
            max_usd_per_call,
            budget_on_heuristic: cfg.flag_is_true("models.cloud_chat.budget_on_heuristic"),
            grok,
            claude,
            // Do not delegate paid credentials to ambient HTTP(S)_PROXY.
            // tls-verifier: platform-public
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs_f64(timeout_sec))
                .build()
                .map_err(|_| HarnessError::config("cannot construct cloud chat client"))?,
            inflight: Mutex::new(BTreeMap::new()),
            spend_file: None,
            spend_retention: crate::common::bounded_log::retention(cfg),
            #[cfg(feature = "test-support")]
            test_fixture,
        })
    }

    #[cfg(feature = "test-support")]
    pub fn test_fixture_mode(&self) -> bool {
        self.test_fixture
    }

    pub fn attach_spend(&mut self, path: PathBuf) {
        self.spend_file = Some(path);
    }

    fn configured(&self, selection: &str) -> Option<&ProviderConfig> {
        let selected = selection.trim();
        if selected.eq_ignore_ascii_case("grok") || selected.eq_ignore_ascii_case("xai") {
            return Some(&self.grok);
        }
        if selected.eq_ignore_ascii_case("claude") || selected.eq_ignore_ascii_case("anthropic") {
            return Some(&self.claude);
        }
        [&self.grok, &self.claude]
            .into_iter()
            .find(|config| selected == config.model)
    }

    pub fn is_cloud_selection(&self, selection: &str) -> bool {
        self.configured(selection).is_some()
    }

    pub fn provider_name(&self, selection: &str) -> Option<&'static str> {
        self.configured(selection).map(|config| config.provider.name())
    }

    pub fn timeout_sec(&self, selection: &str) -> f64 {
        self.configured(selection).map_or(DEFAULT_TIMEOUT_SEC, |c| {
            c.profile.timeout_sec + c.profile.count_timeout_sec
        })
    }

    pub fn selection_status(&self, selection: &str) -> Option<Value> {
        let c = self.configured(selection)?;
        Some(json!({"model":c.model,"provider":c.provider.name(),"cloud":true,
            "enabled":self.enabled && c.enabled,"key_name":c.provider.key_env(),
            "key_present":!c.api_key.is_empty(),"tuning_profile":c.profile,
            "egress_host":match c.provider {Provider::Grok => "api.x.ai", Provider::Claude => "api.anthropic.com"}}))
    }

    pub fn check_selection(&self, selection: &str) -> Result<()> {
        self.ready(selection).map(|_| ())
    }

    fn reserve_request(&self, config: &ProviderConfig) -> Result<()> {
        if config.profile.rpm.is_some() && !config.rate.allow("cloud") {
            return Err(HarnessError::new(
                "CLOUD_RATE_LIMITED",
                "cloud rpm limit reached (counts chats and estimates, not provider requests); try again later",
            ));
        }
        Ok(())
    }

    pub fn abort_in_flight(&self) {
        for (_, token) in std::mem::take(&mut *self.inflight.lock().unwrap_or_else(|p| p.into_inner())) {
            token.cancel();
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn chat(&self, selection: &str, message: &str) -> Result<ChatResult> {
        self.chat_with_source(selection, message, "chat").await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn chat_with_source(&self, selection: &str, message: &str, source: &str) -> Result<ChatResult> {
        let (reply, spend) = self
            .chat_with_pending_spend(selection, message, source, &|| Ok(()))
            .await?;
        spend.landed().await;
        Ok(reply)
    }

    /// [`Self::chat_with_source`] for a caller that stores the reply: the
    /// spend row is handed to the blocking pool, not awaited. An await between
    /// the reply and the caller's own write would let a dropped request bill a
    /// turn it never stores, so the caller queues that write first and only
    /// then awaits [`PendingSpend::landed`]. `authorize` runs before the token
    /// count and before the generation; its error is returned unchanged and
    /// nothing more is sent.
    pub async fn chat_with_pending_spend(
        &self,
        selection: &str,
        message: &str,
        source: &str,
        authorize: &(dyn Fn() -> Result<()> + Sync),
    ) -> Result<(ChatResult, PendingSpend)> {
        let config = self.ready(selection)?;
        self.reserve_request(config)?;
        self.cancellable(self.request(config, message, source, authorize)).await
    }

    /// Counts only the explicitly supplied cloud message, without generating or recording spend.
    pub async fn predict(&self, selection: &str, message: &str) -> Result<SpendPrediction> {
        let config = self.ready(selection)?;
        self.reserve_request(config)?;
        self.cancellable(async { Ok(self.predict_request(config, message).await) })
            .await
    }

    fn ready(&self, selection: &str) -> Result<&ProviderConfig> {
        let config = self
            .configured(selection)
            .ok_or_else(|| err("selected cloud chat model is not configured"))?;
        if !self.enabled || !config.enabled {
            return Err(HarnessError::new(
                "MODEL_PROVIDER_NOT_READY",
                "cloud chat is disabled by local configuration; selection unchanged",
            ));
        }
        if config.api_key.is_empty() {
            return Err(HarnessError::new(
                "MODEL_PROVIDER_NOT_READY",
                format!(
                    "{} is not active; save it in Settings → API Keys and restart; selection unchanged",
                    config.provider.key_env()
                ),
            ));
        }
        Ok(config)
    }

    async fn cancellable<T>(&self, operation: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        let request_id = crate::common::random_urlsafe(16);
        let cancel = CancellationToken::new();
        self.inflight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(request_id.clone(), cancel.clone());
        struct Call<'a> {
            chat: &'a CloudChat,
            id: String,
        }
        impl Drop for Call<'_> {
            fn drop(&mut self) {
                self.chat
                    .inflight
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&self.id);
            }
        }
        let _call = Call {
            chat: self,
            id: request_id,
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(err("cloud chat request cancelled")),
            result = operation => result,
        }
    }

    async fn count_input_tokens(&self, config: &ProviderConfig, message: &str) -> Option<u64> {
        if config.provider != Provider::Claude {
            return None;
        }
        let count_timeout = Duration::from_secs_f64(config.profile.count_timeout_sec);
        // One deadline covers headers, a trickled body, and decoding. Failures
        // discard provider bodies and use the explicitly labelled heuristic.
        tokio::time::timeout(count_timeout, async {
            let mut response = self
                .client
                .post(format!("{}/count_tokens", config.endpoint.trim_end_matches('/')))
                .header("x-api-key", &config.api_key)
                .header("anthropic-version", ANTHROPIC_VERSION)
                .timeout(count_timeout)
                .json(&claude_input(config, message))
                .send()
                .await
                .ok()?;
            if !response.status().is_success()
                || response.content_length().is_some_and(|n| n > MAX_RESPONSE_BYTES as u64)
            {
                return None;
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.ok()? {
                if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                    return None;
                }
                bytes.extend_from_slice(&chunk);
            }
            let body: Value = serde_json::from_slice(&bytes).ok()?;
            body.get("input_tokens")?.as_u64().filter(|n| *n > 0)
        })
        .await
        .ok()
        .flatten()
    }

    async fn predict_request(&self, config: &ProviderConfig, message: &str) -> SpendPrediction {
        let counted = self.count_input_tokens(config, message).await;
        // ponytail: cloud bytes/4 is a rough English estimate, including on CJK;
        // use a provider counter when available, never borrow the local Qwen calibration.
        let input_tokens = counted.unwrap_or_else(|| message.len().div_ceil(4) as u64);
        let estimate = spend::estimate_usd(
            &config.model,
            &UsageTokens {
                input_tokens: Some(input_tokens),
                output_tokens: Some(config.profile.max_output_tokens),
                ..UsageTokens::default()
            },
            config.provider.name(),
        );
        let budget_applies = self.max_usd_per_call.is_some()
            && estimate.usd.is_some()
            && (counted.is_some() || self.budget_on_heuristic);
        SpendPrediction {
            provider: config.provider.name(),
            model: config.model.clone(),
            input_tokens,
            reserved_output_tokens: config.profile.max_output_tokens,
            estimate_source: if counted.is_some() { "vendor_count" } else { "heuristic" },
            usd: estimate.usd,
            priced_as_of: estimate.priced_as_of,
            rates_stale: spend::rates_are_stale(None),
            max_usd_per_call: self.max_usd_per_call,
            budget_applies,
            budget_exceeded: budget_applies
                && estimate
                    .usd
                    .zip(self.max_usd_per_call)
                    .is_some_and(|(usd, cap)| usd > cap),
        }
    }

    async fn request(
        &self,
        config: &ProviderConfig,
        message: &str,
        source: &str,
        authorize: &(dyn Fn() -> Result<()> + Sync),
    ) -> Result<(ChatResult, PendingSpend)> {
        // The caller's authority is re-read before each request leaves: the
        // token count can wait seconds, and the generation is the paid call.
        authorize()?;
        let prediction = self.predict_request(config, message).await;
        if prediction.budget_exceeded {
            return Err(HarnessError::new(
                "CLOUD_CHAT_BUDGET",
                "cloud chat estimate exceeds max_usd_per_call; no generation was sent",
            )
            .detail("prediction", json!(prediction)));
        }
        if config.profile.context_window.is_some_and(|window| {
            prediction
                .input_tokens
                .saturating_add(prediction.reserved_output_tokens)
                > window
        }) {
            return Err(HarnessError::new("CLOUD_CHAT_CONTEXT", "estimated message and reserved output exceed the configured cloud context window; nothing was generated"));
        }
        authorize()?;
        let response = match config.provider {
            Provider::Grok => {
                self.client
                    .post(&config.endpoint)
                    .bearer_auth(&config.api_key)
                    .timeout(Duration::from_secs_f64(config.profile.timeout_sec))
                    .json(&{
                        let mut body = json!({
                        "model": config.model,
                        "input": [{"role": "user", "content": message}],
                        "max_output_tokens": config.profile.max_output_tokens,
                        "store": false,
                        });
                        if let Some(t) = config.profile.temperature {
                            body["temperature"] = json!(t);
                        }
                        body
                    })
                    .send()
                    .await
            }
            Provider::Claude => {
                self.client
                    .post(&config.endpoint)
                    .header("x-api-key", &config.api_key)
                    .header("anthropic-version", ANTHROPIC_VERSION)
                    .timeout(Duration::from_secs_f64(config.profile.timeout_sec))
                    .json(&{
                        let mut body = claude_input(config, message);
                        body["max_tokens"] = json!(config.profile.max_output_tokens);
                        if let Some(t) = config.profile.temperature {
                            body["temperature"] = json!(t);
                        }
                        body
                    })
                    .send()
                    .await
            }
        }
        .map_err(|_| err(format!("{} cloud chat request failed", config.provider.name())))?;
        let status = response.status();
        if !status.is_success() {
            return Err(err(format!(
                "{} cloud chat rejected the request (HTTP {})",
                config.provider.name(),
                status.as_u16()
            )));
        }
        // A 2xx is billed even when its body is never parsed: interrupted,
        // oversized, malformed, or the read cancelled by dropping this future.
        let mut unparsed = UnparsedBill {
            chat: self,
            config,
            source,
            armed: true,
        };
        let fail = |what: &str| err(format!("{} cloud chat {what}", config.provider.name()));
        let mut response = response;
        let mut bytes = Vec::new();
        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(_) => return Err(fail("response was interrupted")),
            };
            if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(fail("response exceeds limit"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let body: Value = serde_json::from_slice(&bytes).map_err(|_| fail("returned malformed JSON"))?;
        // Parsed: the row below carries the reply's own usage.
        unparsed.armed = false;
        let tokens = match config.provider {
            Provider::Grok => spend::parse_grok_usage(body.get("usage")),
            Provider::Claude => spend::parse_claude_usage(body.get("usage")),
        };
        let text = match config.provider {
            Provider::Grok => grok_text(&body),
            Provider::Claude => claude_text(&body),
        };
        // Completion is judged before text: an empty reply cut off by the token cap
        // should say "truncated", not "no text".
        let text = match completion_error(config.provider, &body) {
            Some(error) => Err(error
                .detail("prompt_tokens", tokens.input_tokens.unwrap_or(0))
                .detail("completion_tokens", tokens.output_tokens.unwrap_or(0))
                .detail("usage_reported", tokens.usage_reported())
                .detail("output_bytes", text.as_ref().map_or(0, String::len))),
            None => text,
        };
        let outcome = if text.is_err() {
            Some("failed_after_billing")
        } else {
            None
        };
        let spend = self.start_cloud_spend(config, &body, tokens.clone(), source, outcome);
        let body_text = match text {
            Ok(text) => text,
            Err(error) => {
                // Nothing is stored for a rejected reply, so its row lands first.
                spend.landed().await;
                return Err(error);
            }
        };
        let reply = ChatResult {
            body_text,
            model: body
                .get("model")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or(&config.model)
                .to_string(),
            prompt_tokens: tokens.input_tokens.unwrap_or(0),
            completion_tokens: tokens.output_tokens.unwrap_or(0),
            usage_reported: tokens.usage_reported(),
            reported_prompt_tokens: tokens.input_tokens,
            reported_completion_tokens: tokens.output_tokens,
            initial_prompt_tokens: None,
            initial_prompt_tools: false,
            final_prompt_tools: false,
            initial_prompt_extra_tokens: 0,
            peak_prompt_extra_tokens: 0,
        };
        Ok((reply, spend))
    }

    /// [`Self::record_cloud_spend`] for a reply: the ledger append waits up to
    /// `logging.audit_lease_wait_ms` for a file lease and syncs the file, so
    /// it runs on the blocking pool. The caller awaits the returned row, so it
    /// is in the ledger before the reply returns.
    fn start_cloud_spend(
        &self,
        config: &ProviderConfig,
        body: &Value,
        tokens: UsageTokens,
        source: &str,
        outcome: Option<&str>,
    ) -> PendingSpend {
        let Some(path) = self.spend_file.clone() else {
            return PendingSpend(None);
        };
        let row = spend::row_from_event(&spend::SpendEvent {
            provider: config.provider.name(),
            model: &config.model,
            served_model: body.get("model").and_then(Value::as_str),
            source,
            tokens,
            outcome,
        });
        let retention = self.spend_retention;
        PendingSpend(Some(tokio::task::spawn_blocking(move || {
            spend::append_row_within(&path, &row, retention)
        })))
    }

    /// Inline: the only caller is `UnparsedBill::drop`, which cannot await.
    /// That path is a cancelled or unparsed 2xx; the append is bounded by
    /// `spend::append_row`'s 50 ms lease deadline.
    fn record_cloud_spend(
        &self,
        config: &ProviderConfig,
        body: &Value,
        tokens: UsageTokens,
        source: &str,
        outcome: Option<&str>,
    ) {
        let Some(path) = &self.spend_file else {
            return;
        };
        let served = body.get("model").and_then(Value::as_str);
        spend::record_direct(
            path,
            self.spend_retention.max_bytes,
            spend::SpendEvent {
                provider: config.provider.name(),
                model: &config.model,
                served_model: served,
                source,
                tokens,
                outcome,
            },
        );
    }
}

/// Records one `failed_after_billing` row for a 2xx whose body was never
/// parsed, including when the caller cancels the read by dropping it.
struct UnparsedBill<'a> {
    chat: &'a CloudChat,
    config: &'a ProviderConfig,
    source: &'a str,
    armed: bool,
}

impl Drop for UnparsedBill<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.chat.record_cloud_spend(
                self.config,
                &json!({}),
                UsageTokens::default(),
                self.source,
                Some("failed_after_billing"),
            );
        }
    }
}

fn claude_input(config: &ProviderConfig, message: &str) -> Value {
    json!({"model":config.model,"messages":[{"role":"user","content":message}]})
}

/// Refuse a reply the provider did not report as finished, the way local chat
/// refuses `finish_reason: "length"`: truncated text is never shown or saved as a
/// complete answer. Claude ends normally with `stop_reason: "end_turn"`; this
/// client sends no tools or stop sequences, so any other value, or none, is
/// refused. xAI's Responses API reports `status: "completed"`; `incomplete` or a
/// missing status is refused.
fn completion_error(provider: Provider, body: &Value) -> Option<HarnessError> {
    // Provider text is echoed back only when it looks like an enum value.
    let reported = |pointer: &str| match body.pointer(pointer).and_then(Value::as_str) {
        Some(value) if value.len() <= 40 && value.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') => {
            value.to_string()
        }
        Some(_) => "unrecognized".to_string(),
        None => "missing".to_string(),
    };
    let (field, value, expected, truncated) = match provider {
        Provider::Claude => {
            let reason = reported("/stop_reason");
            if reason == "end_turn" {
                return None;
            }
            let truncated = matches!(reason.as_str(), "max_tokens" | "model_context_window_exceeded");
            ("stop_reason", reason, "stop_reason=end_turn", truncated)
        }
        Provider::Grok => {
            let status = reported("/status");
            if status == "completed" {
                return None;
            }
            let incomplete = reported("/incomplete_details/reason");
            let truncated = status == "incomplete" && incomplete == "max_output_tokens";
            let value = if status == "incomplete" {
                format!("incomplete ({incomplete})")
            } else {
                status
            };
            ("status", value, "status=completed", truncated)
        }
    };
    let name = provider.name();
    let message = if truncated {
        format!(
            "{name} cloud chat output was truncated ({field}={value}); the reply was not saved. Reduce the \
             requested output or raise models.cloud_chat.max_tokens before retrying"
        )
    } else {
        format!(
            "{name} cloud chat did not report a normal completion ({field}={value}; {expected} required); \
             the reply was not saved"
        )
    };
    Some(err(message).detail(field, value))
}

fn grok_text(body: &Value) -> Result<String> {
    let text = body
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
        .filter(|content| content.get("type").and_then(Value::as_str) == Some("output_text"))
        .filter_map(|content| content.get("text").and_then(Value::as_str))
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        return Err(err("Grok cloud chat returned no text"));
    }
    Ok(text)
}

#[cfg(test)]
fn parse_grok(body: &Value) -> Result<(String, u64, u64)> {
    let text = grok_text(body)?;
    let tokens = spend::parse_grok_usage(body.get("usage"));
    Ok((
        text,
        tokens.input_tokens.unwrap_or(0),
        tokens.output_tokens.unwrap_or(0),
    ))
}

fn claude_text(body: &Value) -> Result<String> {
    let text = body
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        return Err(err("Claude cloud chat returned no text"));
    }
    Ok(text)
}

#[cfg(test)]
fn parse_claude(body: &Value) -> Result<(String, u64, u64)> {
    let text = claude_text(body)?;
    let tokens = spend::parse_claude_usage(body.get("usage"));
    Ok((
        text,
        tokens.input_tokens.unwrap_or(0),
        tokens.output_tokens.unwrap_or(0),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Response, StatusCode};
    use axum::response::Redirect;
    use axum::routing::post;
    use axum::Router;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };

    fn enabled_chat() -> CloudChat {
        let cfg = AppConfig::from_str(
            "models:\n  cloud_chat:\n    enabled: true\n    timeout_sec: 5\n    max_tokens: 16\n    grok: { enabled: true, model: grok-test }\n    claude: { enabled: true, model: claude-test }\n",
            std::path::Path::new("config.yaml"),
        )
        .unwrap();
        let mut chat = CloudChat::from_config(&cfg).unwrap();
        chat.grok.api_key = "grok-test-key".into();
        chat.claude.api_key = "claude-test-key".into();
        chat
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn cloud_fixture_requires_loopback_origin_and_synthetic_credentials() {
        let configs = || {
            let config = |provider| ProviderConfig {
                provider,
                enabled: true,
                model: "fixture".into(),
                api_key: String::new(),
                endpoint: String::new(),
                profile: CloudProfile::from_config(
                    &AppConfig::from_str("{}", std::path::Path::new("config.yaml")).unwrap(),
                    provider.name(),
                )
                .unwrap(),
                rate: crate::common::ratelimit::RateLimiter::new(100_000, 60.0),
            };
            (config(Provider::Grok), config(Provider::Claude))
        };
        for invalid in [
            "https://127.0.0.1:8123", // DevSkim: ignore DS162092 because this test asserts rejection without connecting.
            "http://localhost:8123", // DevSkim: ignore DS162092 because this test asserts hostname rejection without connecting.
            "http://example.invalid:8123", // DevSkim: ignore DS137138 because this test asserts non-loopback rejection without connecting.
            "http://192.0.2.1:8123", // DevSkim: ignore DS137138 because this test asserts non-loopback rejection without connecting.
            "http://[2001:db8::1]:8123", // DevSkim: ignore DS137138 because this test asserts non-loopback rejection without connecting.
            "http://127.0.0.1", // DevSkim: ignore DS162092 because this test asserts missing-port rejection without connecting.
            "http://127.0.0.1:0", // DevSkim: ignore DS162092 because this test asserts zero-port rejection without connecting.
            "http://user@127.0.0.1:8123", // DevSkim: ignore DS137138,DS162092 because this test asserts userinfo rejection without connecting.
            "http://:secret@127.0.0.1:8123", // DevSkim: ignore DS137138,DS162092 because this test asserts password rejection without connecting.
            "http://127.0.0.1:8123/v1", // DevSkim: ignore DS162092 because this test asserts path rejection without connecting.
            "http://127.0.0.1:8123/?q=1", // DevSkim: ignore DS162092 because this test asserts query rejection without connecting.
            "http://127.0.0.1:8123/#part", // DevSkim: ignore DS162092 because this test asserts fragment rejection without connecting.
            " http://127.0.0.1:8123", // DevSkim: ignore DS162092 because this test asserts whitespace rejection without connecting.
        ] {
            let (grok, claude) = configs();
            assert!(test_fixture_configs(grok, claude, invalid).is_err(), "{invalid}");
        }
        for valid in [
            "http://127.0.0.1:8123", // DevSkim: ignore DS162092 because this test validates loopback HTTP without connecting.
            "http://[::1]:8123/", // DevSkim: ignore DS137138 because this test validates loopback HTTP without connecting.
        ] {
            let (grok, mut claude) = configs();
            claude.api_key = TEST_CLOUD_KEY.into();
            let (grok, claude) = test_fixture_configs(grok, claude, valid).unwrap();
            assert_eq!(grok.endpoint, format!("{}/responses", valid.trim_end_matches('/')));
            assert_eq!(claude.endpoint, format!("{}/messages", valid.trim_end_matches('/')));
            assert_eq!(grok.api_key, TEST_CLOUD_KEY);
            assert_eq!(claude.api_key, TEST_CLOUD_KEY);
        }
        for provider in [Provider::Grok, Provider::Claude] {
            let (mut grok, mut claude) = configs();
            match provider {
                Provider::Grok => grok.api_key = "operator-key-must-never-leave".into(),
                Provider::Claude => claude.api_key = "operator-key-must-never-leave".into(),
            }
            let error = test_fixture_configs(grok, claude, "http://127.0.0.1:8123") // DevSkim: ignore DS162092 because this test asserts operator-credential rejection without connecting.
                .err()
                .unwrap();
            assert!(!error.to_string().contains("operator-key-must-never-leave"));
        }
    }

    #[tokio::test]
    async fn configured_heuristic_budget_refuses_before_any_generation_or_ledger_write() {
        let hits = Arc::new(AtomicUsize::new(0));
        let generated = hits.clone();
        let (origin, server) = serve(Router::new().route(
            "/responses",
            post(move || {
                generated.fetch_add(1, Ordering::SeqCst);
                async { axum::Json(json!({"output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}],"usage":{"input_tokens":1,"output_tokens":1}})) }
            }),
        )).await;
        let cfg = AppConfig::from_str(
            "models:\n  cloud_chat:\n    enabled: true\n    max_tokens: 100\n    max_usd_per_call: 0.0001\n    budget_on_heuristic: true\n    grok: {enabled: true, model: grok-4.6}\n",
            std::path::Path::new("config.yaml"),
        ).unwrap();
        let mut chat = CloudChat::from_config(&cfg).unwrap();
        chat.grok.api_key = "fixture-only".into();
        chat.grok.endpoint = format!("{origin}/responses");
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("spend.jsonl");
        chat.attach_spend(ledger.clone());
        let result = chat.chat("grok", "中文预算 SECRET_PROMPT").await;
        server.abort();
        assert_eq!(result.unwrap_err().code, "CLOUD_CHAT_BUDGET");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert!(!ledger.exists());
    }

    #[test]
    fn rejects_malformed_limits_without_echoing_values() {
        for (key, values) in [
            (
                "max_tokens",
                vec![
                    "'private-canary'",
                    "'16'",
                    "2.5",
                    "-1",
                    "null",
                    "true",
                    "[]",
                    "0",
                    "32769",
                ],
            ),
            (
                "timeout_sec",
                vec![
                    "'private-canary'",
                    "'2'",
                    "null",
                    "true",
                    "[]",
                    ".nan",
                    ".inf",
                    "0",
                    "721",
                ],
            ),
            (
                "count_timeout_sec",
                vec![
                    "'private-canary'",
                    "'2'",
                    "null",
                    "true",
                    "[]",
                    ".nan",
                    ".inf",
                    "0",
                    "11",
                ],
            ),
        ] {
            for value in values {
                let cfg = AppConfig::from_str(
                    &format!("models: {{cloud_chat: {{{key}: {value}}}}}"),
                    std::path::Path::new("config.yaml"),
                )
                .unwrap();
                let error = CloudChat::from_config(&cfg).unwrap_err();
                assert_eq!(error.code, "CONFIG_ERROR");
                assert!(error.message.contains(key));
                assert!(!error.message.contains("private-canary"));
            }
        }
    }

    #[test]
    fn budget_configuration_is_explicit_and_invalid_caps_fail_closed() {
        let config = |key: &str, value: &str| {
            AppConfig::from_str(
                &format!("models:\n  cloud_chat:\n    {key}: {value}\n"),
                std::path::Path::new("config.yaml"),
            )
            .unwrap()
        };
        for value in ["0", "-1", ".inf", ".nan", "true", "'0.1'", "[]"] {
            assert!(
                CloudChat::from_config(&config("max_usd_per_call", value)).is_err(),
                "{value}"
            );
        }
        for value in ["0", "11", ".nan", "null", "'2'"] {
            assert!(
                CloudChat::from_config(&config("count_timeout_sec", value)).is_err(),
                "{value}"
            );
        }
        assert!(CloudChat::from_config(&config("max_usd_per_call", "null"))
            .unwrap()
            .max_usd_per_call
            .is_none());
        assert_eq!(
            CloudChat::from_config(&config("max_usd_per_call", "0.1"))
                .unwrap()
                .max_usd_per_call,
            Some(0.1)
        );
        assert!(
            !CloudChat::from_config(&config("budget_on_heuristic", "'true'"))
                .unwrap()
                .budget_on_heuristic
        );
        let seed = AppConfig::from_str(AppConfig::embedded_default(), std::path::Path::new("config.yaml")).unwrap();
        let chat = CloudChat::from_config(&seed).unwrap();
        assert!(chat.max_usd_per_call.is_none());
        assert!(!chat.budget_on_heuristic);
    }

    #[tokio::test]
    async fn prediction_reserves_output_keeps_cjk_heuristic_explicit_and_unknown_models_unpriced() {
        let mut chat = enabled_chat();
        chat.grok.model = "grok-4.6".into();
        chat.max_usd_per_call = Some(0.000001);
        // An invalid endpoint proves Grok prediction makes no network request.
        chat.grok.endpoint = "invalid endpoint".into();
        let message = "中文budget";
        let prediction = chat.predict("grok", message).await.unwrap();
        assert_eq!(prediction.input_tokens, 3); // Two Han characters (6 bytes) plus six ASCII bytes.
        assert_eq!(prediction.reserved_output_tokens, 16);
        assert_eq!(prediction.estimate_source, "heuristic");
        assert!((prediction.usd.unwrap() - (3.0 * 2.0 + 16.0 * 6.0) / 1_000_000.0).abs() < 1e-12);
        assert!(!prediction.budget_applies);
        assert!(!prediction.budget_exceeded);
        chat.grok.model = "grok-unknown".into();
        chat.budget_on_heuristic = true;
        let unknown = chat.predict("grok", message).await.unwrap();
        assert!(unknown.usd.is_none());
        assert!(!unknown.budget_applies);
        assert!(!unknown.budget_exceeded);
        assert!(chat.predict("qwen3.8:27b-mlx", message).await.is_err());
        chat.grok.api_key.clear();
        assert!(chat.predict("grok", message).await.is_err());
    }

    #[tokio::test]
    async fn claude_counter_prices_identical_input_and_refuses_only_above_the_cap() {
        let requests = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let counted = requests.clone();
        let generated = requests.clone();
        let (origin, server) = serve(Router::new()
            .route("/messages/count_tokens", post(move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                assert_eq!(headers["x-api-key"], "claude-test-key");
                assert_eq!(headers["anthropic-version"], ANTHROPIC_VERSION);
                counted.lock().unwrap().push(("count".into(), body));
                async { axum::Json(json!({"input_tokens":25})) }
            }))
            .route("/messages", post(move |axum::Json(body): axum::Json<Value>| {
                generated.lock().unwrap().push(("generate".into(), body));
                async { axum::Json(json!({"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":25,"output_tokens":1}})) }
            }))).await;
        let mut chat = enabled_chat();
        chat.claude.model = "claude-sonnet-5".into();
        chat.claude.endpoint = format!("{origin}/messages");
        chat.max_usd_per_call = Some(0.0001);
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("spend.jsonl");
        chat.attach_spend(ledger.clone());
        let prediction = chat.predict("claude", "中文 private draft").await.unwrap();
        assert_eq!(prediction.estimate_source, "vendor_count");
        assert_eq!(prediction.input_tokens, 25);
        assert!((prediction.usd.unwrap() - 0.00021).abs() < 1e-12);
        assert!(prediction.budget_exceeded);
        assert!(!ledger.exists());
        let refused = chat.chat("claude", "中文 private draft").await.unwrap_err();
        assert_eq!(refused.code, "CLOUD_CHAT_BUDGET");
        assert!(!serde_json::to_string(&refused.details)
            .unwrap()
            .contains("private draft"));
        assert!(requests.lock().unwrap().iter().all(|(kind, _)| kind == "count"));
        assert!(!ledger.exists());
        chat.max_usd_per_call = prediction.usd; // Equal to cap is allowed.
        assert_eq!(chat.chat("claude", "中文 private draft").await.unwrap().body_text, "ok");
        let requests = requests.lock().unwrap();
        let count = &requests[0].1;
        let generation = &requests.last().unwrap().1;
        assert_eq!(
            count,
            &json!({"model":"claude-sonnet-5","messages":[{"role":"user","content":"中文 private draft"}]})
        );
        assert_eq!(count["messages"], generation["messages"]);
        assert_eq!(count["model"], generation["model"]);
        assert_eq!(generation["max_tokens"], 16);
        let recorded = std::fs::read_to_string(ledger).unwrap();
        assert_eq!(recorded.lines().count(), 1);
        assert!(!recorded.contains("private draft"));
        assert!(!recorded.contains("claude-test-key"));
        server.abort();
    }

    #[tokio::test]
    async fn counter_failures_fall_back_without_following_redirects_or_blocking_on_a_trickled_body() {
        let mode = Arc::new(AtomicUsize::new(0));
        let counter_mode = mode.clone();
        let redirected = Arc::new(AtomicUsize::new(0));
        let sink = redirected.clone();
        let (origin, server) = serve(
            Router::new()
                .route(
                    "/messages/count_tokens",
                    post(move || {
                        let mode = counter_mode.load(Ordering::SeqCst);
                        async move {
                            match mode {
                                0 => Response::builder()
                                    .status(500)
                                    .body(Body::from("PRIVATE_PROVIDER_ERROR"))
                                    .unwrap(),
                                1 => Response::new(Body::from("bad JSON")),
                                2 => Response::new(Body::from(r#"{"input_tokens":"25"}"#)),
                                3 => Response::new(Body::from(r#"{"input_tokens":0}"#)),
                                4 => Response::builder()
                                    .status(307)
                                    .header(header::LOCATION, "/sink")
                                    .body(Body::empty())
                                    .unwrap(),
                                5 => Response::new(Body::from_stream(futures_util::stream::iter([
                                    Ok::<_, std::io::Error>(vec![b' '; MAX_RESPONSE_BYTES / 2]),
                                    Ok(vec![b' '; MAX_RESPONSE_BYTES / 2 + 1]),
                                ]))),
                                6 => Response::new(Body::from_stream(futures_util::stream::unfold(
                                    false,
                                    |sent| async move {
                                        if sent {
                                            std::future::pending::<()>().await;
                                        }
                                        Some((Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"{")), true))
                                    },
                                ))),
                                _ => std::future::pending::<Response<Body>>().await,
                            }
                        }
                    }),
                )
                .route(
                    "/sink",
                    post(move || {
                        sink.fetch_add(1, Ordering::SeqCst);
                        async { StatusCode::OK }
                    }),
                ),
        )
        .await;
        let mut chat = enabled_chat();
        chat.claude.model = "claude-sonnet-5".into();
        chat.claude.endpoint = format!("{origin}/messages");
        chat.claude.profile.count_timeout_sec = 0.1;
        chat.max_usd_per_call = Some(0.000001);
        for case in 0..8 {
            mode.store(case, Ordering::SeqCst);
            let prediction = tokio::time::timeout(Duration::from_secs(2), chat.predict("claude", "中文abcdef"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(prediction.estimate_source, "heuristic", "case {case}");
            assert_eq!(prediction.input_tokens, 3);
            assert!(!prediction.budget_applies);
            assert!(!serde_json::to_string(&prediction)
                .unwrap()
                .contains("PRIVATE_PROVIDER_ERROR"));
        }
        assert_eq!(redirected.load(Ordering::SeqCst), 0);
        server.abort();
    }

    #[tokio::test]
    async fn cancelling_during_token_count_never_generates_and_unregisters_the_call() {
        let counted = Arc::new(tokio::sync::Notify::new());
        let arrived = counted.clone();
        let generated = Arc::new(AtomicUsize::new(0));
        let hits = generated.clone();
        let (origin, server) = serve(
            Router::new()
                .route(
                    "/messages/count_tokens",
                    post(move || {
                        arrived.notify_one();
                        async { std::future::pending::<StatusCode>().await }
                    }),
                )
                .route(
                    "/messages",
                    post(move || {
                        hits.fetch_add(1, Ordering::SeqCst);
                        async { StatusCode::OK }
                    }),
                ),
        )
        .await;
        let mut chat = enabled_chat();
        chat.claude.endpoint = format!("{origin}/messages");
        let chat = Arc::new(chat);
        let call_chat = chat.clone();
        let call = tokio::spawn(async move { call_chat.chat("claude", "private").await });
        tokio::time::timeout(Duration::from_secs(1), counted.notified())
            .await
            .unwrap();
        chat.abort_in_flight();
        assert!(call.await.unwrap().unwrap_err().message.contains("cancelled"));
        assert!(chat.inflight.lock().unwrap().is_empty());
        assert_eq!(generated.load(Ordering::SeqCst), 0);
        assert!(chat.predict("grok", "next request").await.is_ok());
        server.abort();
    }

    #[tokio::test]
    async fn an_authority_lost_during_the_token_count_sends_no_generation() {
        let counted = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (arrived, released) = (counted.clone(), release.clone());
        let generated = Arc::new(AtomicUsize::new(0));
        let hits = generated.clone();
        let (origin, server) = serve(
            Router::new()
                .route(
                    "/messages/count_tokens",
                    post(move || {
                        let (arrived, released) = (arrived.clone(), released.clone());
                        async move {
                            arrived.notify_one();
                            released.notified().await;
                            axum::Json(json!({"input_tokens":25}))
                        }
                    }),
                )
                .route(
                    "/messages",
                    post(move || {
                        hits.fetch_add(1, Ordering::SeqCst);
                        async { axum::Json(json!({"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":25,"output_tokens":1}})) }
                    }),
                ),
        )
        .await;
        let mut chat = enabled_chat();
        chat.claude.endpoint = format!("{origin}/messages");
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("spend.jsonl");
        chat.attach_spend(ledger.clone());
        let chat = Arc::new(chat);
        let changed = Arc::new(AtomicBool::new(false));
        let (call_chat, revoked) = (chat.clone(), changed.clone());
        let call = tokio::spawn(async move {
            let authorize = || {
                if revoked.load(Ordering::SeqCst) {
                    Err(HarnessError::new(
                        "CHAT_ACCOUNT_CHANGED",
                        "the account changed during this turn",
                    ))
                } else {
                    Ok(())
                }
            };
            call_chat
                .chat_with_pending_spend("claude", "private", "chat", &authorize)
                .await
                .map(|(reply, _)| reply)
        });
        tokio::time::timeout(Duration::from_secs(1), counted.notified())
            .await
            .unwrap();
        changed.store(true, Ordering::SeqCst);
        release.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            generated.load(Ordering::SeqCst),
            0,
            "a generation was sent after authority was lost"
        );
        assert_eq!(result.unwrap_err().code, "CHAT_ACCOUNT_CHANGED");
        // Already lost before the call: not even the count leaves (it would park).
        let refused = tokio::time::timeout(
            Duration::from_secs(1),
            chat.chat_with_pending_spend("claude", "private", "chat", &|| {
                Err(HarnessError::new("CHAT_ACCOUNT_CHANGED", "changed"))
            }),
        )
        .await
        .expect("a token count was sent after authority was lost");
        assert_eq!(
            refused.map(|(reply, _)| reply).unwrap_err().code,
            "CHAT_ACCOUNT_CHANGED"
        );
        assert!(!ledger.exists());
        assert!(chat.inflight.lock().unwrap().is_empty());
        server.abort();
    }

    async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
        let origin = format!("http://{}", listener.local_addr().unwrap()); // DevSkim: ignore DS137138 because this test-only provider has no real credentials and binds only to loopback.
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (origin, task)
    }

    fn grok_body(len: usize) -> Vec<u8> {
        let prefix =
            br#"{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}],"usage":{},"padding":""#;
        let suffix = br#""}"#;
        assert!(len >= prefix.len() + suffix.len());
        [
            prefix.as_slice(),
            &vec![b'x'; len - prefix.len() - suffix.len()],
            suffix.as_slice(),
        ]
        .concat()
    }

    #[test]
    fn provider_parsers_accept_only_nonempty_text() {
        let grok = json!({
            "output": [{"type":"message","content":[{"type":"output_text","text":"hi"}]}],
            "usage":{"input_tokens":2,"output_tokens":3}
        });
        assert_eq!(parse_grok(&grok).unwrap(), ("hi".into(), 2, 3));
        let claude = json!({"content":[{"type":"text","text":"hello"}],"usage":{"input_tokens":4,"output_tokens":5}});
        assert_eq!(parse_claude(&claude).unwrap(), ("hello".into(), 4, 5));
        assert!(parse_grok(&json!({})).is_err());
        assert!(parse_claude(&json!({"content":[]})).is_err());
        let missing = json!({"output":[{"type":"message","content":[{"type":"output_text","text":"hi"}]}],"usage":{}});
        assert!(!spend::parse_grok_usage(missing.get("usage")).usage_reported());
    }

    #[test]
    fn cloud_replies_must_report_a_normal_completion() {
        let claude = |reason: Value| json!({"content":[{"type":"text","text":"partial"}],"stop_reason":reason});
        assert!(completion_error(Provider::Claude, &claude(json!("end_turn"))).is_none());
        for reason in ["max_tokens", "model_context_window_exceeded"] {
            let error = completion_error(Provider::Claude, &claude(json!(reason))).unwrap();
            assert!(error.message.contains("truncated"), "{reason}: {}", error.message);
            assert_eq!(error.details["stop_reason"], reason);
        }
        for reason in [
            json!("refusal"),
            json!("stop_sequence"),
            json!("tool_use"),
            json!("pause_turn"),
            json!(null),
            json!(42),
        ] {
            let error = completion_error(Provider::Claude, &claude(reason.clone())).unwrap();
            assert!(error.message.contains("did not report a normal completion"), "{reason}");
        }
        let missing = completion_error(Provider::Claude, &json!({"content":[]})).unwrap();
        assert!(missing.message.contains("stop_reason=missing"), "{}", missing.message);
        // Provider text is not reflected back unless it looks like an enum value.
        let odd = completion_error(Provider::Claude, &claude(json!("<b>PRIVATE</b>"))).unwrap();
        assert!(!odd.message.contains("PRIVATE"));
        assert_eq!(odd.details["stop_reason"], "unrecognized");

        let grok = |status: Value, details: Value| json!({"status":status,"incomplete_details":details,"output":[]});
        assert!(completion_error(Provider::Grok, &grok(json!("completed"), json!(null))).is_none());
        let cut = completion_error(
            Provider::Grok,
            &grok(json!("incomplete"), json!({"reason":"max_output_tokens"})),
        )
        .unwrap();
        assert!(cut.message.contains("truncated") && cut.message.contains("max_output_tokens"));
        for (status, details) in [
            (json!("incomplete"), json!({"reason":"content_filter"})),
            (json!("in_progress"), json!(null)),
            (json!(null), json!(null)),
        ] {
            let error = completion_error(Provider::Grok, &grok(status.clone(), details)).unwrap();
            assert!(error.message.contains("did not report a normal completion"), "{status}");
        }
        let missing = completion_error(Provider::Grok, &json!({"output":[]})).unwrap();
        assert!(missing.message.contains("status=missing"), "{}", missing.message);
    }

    #[tokio::test]
    async fn truncated_cloud_replies_are_billed_refused_and_never_returned() {
        let (origin, server) = serve(
            Router::new()
                .route(
                    "/messages",
                    post(|| async {
                        axum::Json(json!({"content":[{"type":"text","text":"PARTIAL_ANSWER"}],"stop_reason":"max_tokens","usage":{"input_tokens":7,"output_tokens":16}}))
                    }),
                )
                .route(
                    "/responses",
                    post(|| async {
                        axum::Json(json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"message","content":[{"type":"output_text","text":"PARTIAL_ANSWER"}]}],"usage":{"input_tokens":7,"output_tokens":16}}))
                    }),
                ),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("spend.jsonl");
        let mut chat = enabled_chat();
        chat.claude.endpoint = format!("{origin}/messages");
        chat.grok.endpoint = format!("{origin}/responses");
        chat.attach_spend(ledger.clone());
        for provider in ["claude", "grok"] {
            let refused = chat.chat(provider, "PRIVATE_PROMPT").await.unwrap_err();
            assert_eq!(refused.code, LLM_ERROR_CODE);
            assert!(refused.message.contains("truncated"), "{provider}: {}", refused.message);
            assert_eq!(refused.details["completion_tokens"], 16);
            assert_eq!(refused.details["usage_reported"], true);
            assert_eq!(refused.details["output_bytes"], "PARTIAL_ANSWER".len());
            let shown = format!("{} {}", refused.message, refused.details);
            assert!(!shown.contains("PARTIAL_ANSWER") && !shown.contains("PRIVATE_PROMPT"));
        }
        // Billed once each, recorded as unusable, with no content in the ledger.
        let rows = std::fs::read_to_string(&ledger).unwrap();
        assert_eq!(rows.lines().count(), 2);
        assert_eq!(rows.matches("failed_after_billing").count(), 2);
        assert!(!rows.contains("PARTIAL_ANSWER") && !rows.contains("PRIVATE_PROMPT"));
        server.abort();
    }

    #[tokio::test]
    async fn interrupted_2xx_body_is_billed_and_named_as_interrupted() {
        let (origin, server) = serve(Router::new().route(
            "/responses",
            post(|| async {
                // Headers and a first chunk reach the client; then the body dies.
                Response::new(Body::from_stream(futures_util::stream::unfold(0, |step| async move {
                    match step {
                        0 => Some((Ok(axum::body::Bytes::from_static(b"{\"status\":")), 1)),
                        1 => {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            Some((Err(std::io::Error::other("reset")), 2))
                        }
                        _ => None,
                    }
                })))
            }),
        ))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("spend.jsonl");
        let mut chat = enabled_chat();
        chat.grok.endpoint = format!("{origin}/responses");
        chat.attach_spend(ledger.clone());
        let err = chat.chat("grok", "PRIVATE_PROMPT").await.unwrap_err();
        assert!(err.message.contains("interrupted"), "{}", err.message);
        let rows = std::fs::read_to_string(&ledger).unwrap();
        assert_eq!(rows.lines().count(), 1);
        assert!(rows.contains("failed_after_billing"));
        assert!(!rows.contains("PRIVATE_PROMPT"));
        server.abort();
    }

    #[tokio::test]
    async fn cancelling_a_2xx_body_read_is_billed_once() {
        let streaming = Arc::new(tokio::sync::Notify::new());
        let started = streaming.clone();
        let (origin, server) = serve(Router::new().route(
            "/responses",
            post(move || {
                let started = started.clone();
                async move {
                    // Headers and a first chunk go out; the rest never arrives.
                    Response::new(Body::from_stream(futures_util::stream::unfold(0, move |step| {
                        let started = started.clone();
                        async move {
                            if step > 0 {
                                started.notify_one();
                                std::future::pending::<()>().await;
                            }
                            Some((Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"{")), 1))
                        }
                    })))
                }
            }),
        ))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("spend.jsonl");
        let mut chat = enabled_chat();
        chat.grok.endpoint = format!("{origin}/responses");
        chat.attach_spend(ledger.clone());
        let chat = Arc::new(chat);
        let call_chat = chat.clone();
        let call = tokio::spawn(async move { call_chat.chat("grok", "PRIVATE_PROMPT").await });
        tokio::time::timeout(Duration::from_secs(5), streaming.notified())
            .await
            .unwrap();
        // The server polls the body before the client reads the headers; let
        // the 2xx status land so the cancel interrupts the body, not the send.
        tokio::time::sleep(Duration::from_millis(200)).await;
        chat.abort_in_flight();
        assert!(call.await.unwrap().unwrap_err().message.contains("cancelled"));
        let rows = std::fs::read_to_string(&ledger).unwrap();
        assert_eq!(rows.lines().count(), 1);
        assert!(rows.contains("failed_after_billing"));
        assert!(!rows.contains("PRIVATE_PROMPT"));
        server.abort();
    }

    #[tokio::test]
    async fn empty_text_2xx_appends_failed_after_billing_without_prompt_or_key() {
        let dir = tempfile::tempdir().unwrap();
        let spend = dir.path().join("spend.jsonl");
        let (origin, server) = serve(Router::new().route(
            "/empty",
            post(|| async {
                Response::builder()
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"status":"completed","output":[],"usage":{"input_tokens":2,"output_tokens":0,"cost_in_usd_ticks":1}}"#,
                    ))
                    .unwrap()
            }),
        ))
        .await;
        let mut chat = enabled_chat();
        chat.attach_spend(spend.clone());
        chat.grok.endpoint = format!("{origin}/empty");
        let err = chat.chat("grok", "secret-prompt-text").await.unwrap_err();
        assert!(err.message.contains("no text"), "{}", err.message);
        let text = std::fs::read_to_string(&spend).unwrap();
        assert!(text.contains("failed_after_billing"));
        assert!(text.contains("\"usage_missing\":false"));
        assert!(!text.contains("secret-prompt-text"));
        assert!(!text.contains("grok-test-key"));
        assert!(!text.contains("\"usd\""));
        server.abort();
    }

    #[test]
    fn shipped_config_selects_only_the_named_cloud_models() {
        let cfg = AppConfig::from_str(AppConfig::embedded_default(), std::path::Path::new("config.yaml")).unwrap();
        let cloud = CloudChat::from_config(&cfg).unwrap();
        assert!(cloud.is_cloud_selection("grok"));
        assert!(cloud.is_cloud_selection("grok-4.6"));
        assert!(cloud.is_cloud_selection("claude"));
        assert!(cloud.is_cloud_selection("aNtHrOpIc"));
        assert!(cloud.is_cloud_selection("XaI"));
        assert!(cloud.is_cloud_selection("claude-opus-5-5"));
        assert!(!cloud.is_cloud_selection("claude-sonnet-5"));
        assert!(!cloud.is_cloud_selection("qwen3.8:27b-mlx"));
    }

    #[tokio::test]
    async fn cloud_transport_refuses_redirects_and_bounds_success_bodies() {
        let hits = Arc::new(AtomicUsize::new(0));
        let sink_hits = hits.clone();
        let (sink, sink_task) = serve(Router::new().route(
            "/sink",
            post(move || {
                let hits = sink_hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                }
            }),
        ))
        .await;
        let redirect_target = format!("{sink}/sink");
        let (redirect, redirect_task) = serve(Router::new().route(
            "/redirect",
            post(move || {
                let target = redirect_target.clone();
                async move { Redirect::temporary(&target) }
            }),
        ))
        .await;

        let exact = axum::body::Bytes::from(grok_body(MAX_RESPONSE_BYTES));
        let over = axum::body::Bytes::from(grok_body(MAX_RESPONSE_BYTES + 1));
        let (responses, response_task) = serve(
            Router::new()
                .route(
                    "/exact",
                    post(move || {
                        let body = exact.clone();
                        async move {
                            Response::builder()
                                .header(header::CONTENT_TYPE, "application/json")
                                .body(Body::from(body))
                                .unwrap()
                        }
                    }),
                )
                .route(
                    "/over",
                    post(move || {
                        let body = over.clone();
                        async move {
                            let split = MAX_RESPONSE_BYTES / 2;
                            let chunks = vec![
                                Ok::<_, std::convert::Infallible>(body.slice(..split)),
                                Ok(body.slice(split..)),
                            ];
                            Response::builder()
                                .header(header::CONTENT_TYPE, "application/json")
                                .body(Body::from_stream(futures_util::stream::iter(chunks)))
                                .unwrap()
                        }
                    }),
                ),
        )
        .await;

        let mut chat = enabled_chat();
        chat.claude.endpoint = format!("{redirect}/redirect");
        let refused = chat.chat("claude", "secret").await.unwrap_err();
        assert!(refused.message.contains("HTTP 307"), "{}", refused.message);
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        chat.grok.endpoint = format!("{responses}/exact");
        assert_eq!(chat.chat("grok", "hello").await.unwrap().body_text, "ok");
        chat.grok.endpoint = format!("{responses}/over");
        assert!(chat
            .chat("grok", "hello")
            .await
            .unwrap_err()
            .message
            .contains("response exceeds limit"));

        sink_task.abort();
        redirect_task.abort();
        response_task.abort();
    }

    #[tokio::test]
    async fn dropping_a_cloud_call_unregisters_it() {
        let (origin, server) = serve(Router::new().route(
            "/pending",
            post(|| async { std::future::pending::<StatusCode>().await }),
        ))
        .await;
        let mut chat = enabled_chat();
        chat.grok.endpoint = format!("{origin}/pending");
        let chat = Arc::new(chat);
        let task_chat = chat.clone();
        let call = tokio::spawn(async move { task_chat.chat("grok", "hello").await });
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if chat.inflight.lock().unwrap_or_else(|p| p.into_inner()).len() == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        call.abort();
        let _ = call.await;
        assert!(chat.inflight.lock().unwrap_or_else(|p| p.into_inner()).is_empty());
        server.abort();
    }
}
