//! Remote adjudication through an OpenAI-compatible or Anthropic endpoint.
//!
//! Compiled only with the `remote-ai` feature, and inert until a caller both
//! configures an endpoint and flips the consent switch — a network client that
//! can see a file list should never be on by accident.
//!
//! What is sent, and what is not:
//!
//! * **Sent:** the redacted path (`~/Downloads/x.dmg`), whether it is a
//!   directory, its size, its age in days, its family, and the rule signals
//!   that nominated it.
//! * **Never sent:** the real absolute path, the API key's owner's other
//!   candidates, file contents, or anything about candidates whose family is
//!   not model-adjudicable (the router removes those before this code runs).
//!
//! The response is validated by [`crate::adjudicate::apply_remote_verdicts`]
//! before it can influence anything, so a malformed or adversarial answer can
//! only ever produce `Review`.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::adjudicate::{
    apply_remote_verdicts, parse_raw_response, sanitize_maintenance, AdjudicateError, Guardrails,
};
use crate::candidate::Candidate;
use crate::prompt;
use crate::reason::Verdict;
use crate::route::RemoteAdjudicator;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use sift_apps::ScanContext;

/// Live flags polled while a rate-limited request is backing off.
///
/// The default back-off after a rate limit can run several hours (up to
/// [`MAX_RETRY_ATTEMPTS`] sleeps). Without these flags nothing could interrupt
/// that sleep: cancelling the run or withdrawing AI consent in settings would
/// not take effect until the retries were exhausted. Clone the handle and flip
/// it from another thread.
#[derive(Clone)]
pub struct RetrySignals {
    cancel: Arc<AtomicBool>,
    consent: Arc<AtomicBool>,
    check: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl Default for RetrySignals {
    /// A standalone set with consent granted, for callers that never flip
    /// either flag.
    fn default() -> Self {
        Self::new(true)
    }
}

impl RetrySignals {
    /// Start with a specific consent state.
    pub fn new(consent: bool) -> Self {
        Self {
            cancel: Arc::new(AtomicBool::new(false)),
            consent: Arc::new(AtomicBool::new(consent)),
            check: None,
        }
    }

    /// Recheck the caller's live settings before each batch and during back-off.
    pub fn with_consent_check(mut self, check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.check = Some(Arc::new(check));
        self
    }

    /// Ask the waiting loop to give up.
    pub fn cancel(&self) {
        self.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Withdraw the consent the wait was granted under.
    pub fn withdraw_consent(&self) {
        self.consent
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn consent_granted(&self) -> bool {
        self.consent.load(std::sync::atomic::Ordering::SeqCst)
            && self.check.as_ref().is_none_or(|check| check())
    }
}

/// Wire format of the provider's chat API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// OpenAI-compatible `/chat/completions` with a bearer token.
    OpenAi,
    /// OpenAI `/responses`, non-streaming with `store: false`.
    Responses,
    /// Anthropic `/v1/messages` with `x-api-key` and `anthropic-version`.
    Anthropic,
}

/// Connection and consent settings for a remote adjudicator.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LlmConfig {
    /// Provider label recorded in verdict sources, e.g. `ark`, `openai`.
    pub provider: String,
    /// Full request URL.
    pub endpoint: String,
    pub model: String,
    pub api_key: String,
    custom_headers: Option<HeaderMap>,
    pub timeout: Duration,
    /// Candidates per request. Smaller batches are easier for a model to answer
    /// consistently and easier to retry.
    pub batch_size: usize,
    /// Language the model should write its reasons in, as a BCP-47 tag.
    pub language: String,
    /// Whether the user has explicitly agreed to send file metadata off the
    /// machine. [`LlmConfig::new`] starts at `false`.
    pub consent: bool,
    /// Wire format spoken by the endpoint.
    pub protocol: Protocol,
}

impl std::fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmConfig")
            .field("protocol", &self.protocol)
            .field("consent", &self.consent)
            .finish_non_exhaustive()
    }
}

/// Parse once on save and again before use, including credentials edited on disk.
/// The error deliberately carries neither the offending field nor its value.
pub fn custom_headers<'a>(
    fields: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<HeaderMap, AdjudicateError> {
    let invalid = || AdjudicateError::NotConfigured("invalid custom headers".into());
    let mut headers = HeaderMap::new();
    for (name, value) in fields {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
        if matches!(
            name.as_str(),
            "host"
                | "content-length"
                | "connection"
                | "transfer-encoding"
                | "te"
                | "trailer"
                | "upgrade"
                | "keep-alive"
                | "expect"
                | "content-type"
                | "content-encoding"
                | "accept-encoding"
                | "anthropic-version"
        ) || name.as_str().starts_with("proxy-")
            || headers.contains_key(&name)
            || value.trim().is_empty()
            || value
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err(invalid());
        }
        let mut value = HeaderValue::from_bytes(value.as_bytes()).map_err(|_| invalid())?;
        value.set_sensitive(true);
        headers.try_insert(name, value).map_err(|_| invalid())?;
    }
    if headers.is_empty() {
        return Err(invalid());
    }
    Ok(headers)
}

impl LlmConfig {
    /// A configured but **not consented** provider. Every field is required
    /// because a half-configured provider should fail loudly, not degrade into
    /// odd answers.
    pub fn new(
        provider: impl Into<String>,
        endpoint: impl Into<String>,
        model: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            endpoint: endpoint.into(),
            model: model.into(),
            api_key: api_key.into(),
            custom_headers: None,
            timeout: Duration::from_secs(45),
            batch_size: 30,
            language: "zh".to_string(),
            consent: false,
            protocol: Protocol::OpenAi,
        }
    }

    /// Replace key authentication entirely, including any key already set.
    pub fn with_custom_headers<'a>(
        mut self,
        fields: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self, AdjudicateError> {
        self.custom_headers = Some(custom_headers(fields)?);
        self.api_key.clear();
        Ok(self)
    }

    /// Record the user's explicit agreement to transmit file metadata.
    pub fn with_consent(mut self) -> Self {
        self.consent = true;
        self
    }

    /// Override the request timeout (default 45 s).
    pub fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_protocol(mut self, protocol: Protocol) -> Self {
        self.protocol = protocol;
        self
    }

    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = language.into();
        self
    }

    pub fn with_batch_size(mut self, size: usize) -> Self {
        self.batch_size = size.max(1);
        self
    }

    /// Whether this configuration may actually be used.
    pub fn is_usable(&self) -> bool {
        self.consent
            && !self.endpoint.trim().is_empty()
            && !self.model.trim().is_empty()
            && (self.custom_headers.is_some() || !self.api_key.trim().is_empty())
    }
}

/// Rate-limit retries before giving up. With the half-hour default back-off,
/// nine attempts span roughly four hours.
const MAX_RETRY_ATTEMPTS: usize = 9;

/// How a rate-limit wait ended.
enum WaitOutcome {
    /// The full back-off elapsed; the caller may retry.
    Elapsed,
    /// The cancel flag was flipped during the wait.
    Cancelled,
    /// Consent was withdrawn during the wait.
    ConsentWithdrawn,
}

/// Build the system and user messages for one batch.
///
/// The remote client and the offline simulator share one contract in
/// [`crate::prompt`]: the prompt asks for a JSON object with a `verdicts`
/// array, matching the `response_format: json_object` sent below. The parser
/// still tolerates a bare array, so providers that ignore response_format
/// keep working.
pub fn build_prompt(batch: &[Candidate], language: &str) -> (String, String) {
    prompt::build(batch, language)
}

/// Explicit-clock variant, for reproducible tests.
pub fn build_prompt_at(batch: &[Candidate], language: &str, now_ms: i64) -> (String, String) {
    prompt::build_at(batch, language, now_ms)
}

/// A remote adjudicator with selectable wire format and authentication.
pub struct OpenAiCompatibleAdjudicator {
    config: LlmConfig,
    client: reqwest::blocking::Client,
    signals: RetrySignals,
    /// Model maintenance suggestions collected from the latest batch. Drained
    /// by the analyzer after the batch; never executed directly.
    maintenance: Mutex<Vec<sift_apps::MaintenanceHint>>,
}

impl OpenAiCompatibleAdjudicator {
    /// Build a client. Fails when consent is missing: constructing the
    /// adjudicator is the point of no return, so it is refused there rather
    /// than at request time.
    pub fn new(config: LlmConfig) -> Result<Self, AdjudicateError> {
        if !config.consent {
            return Err(AdjudicateError::NotConfigured(
                "remote adjudication requires explicit consent".to_string(),
            ));
        }
        if !config.is_usable() {
            return Err(AdjudicateError::NotConfigured(
                "endpoint, model and credentials are required".to_string(),
            ));
        }
        let url = reqwest::Url::parse(&config.endpoint)
            .map_err(|_| AdjudicateError::NotConfigured("invalid endpoint".into()))?;
        if !url.username().is_empty()
            || url.password().is_some()
            || !matches!(url.scheme(), "http" | "https")
            || (config.custom_headers.is_some()
                && url.scheme() == "http"
                && !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
        {
            return Err(AdjudicateError::NotConfigured("invalid endpoint".into()));
        }
        let client = reqwest::blocking::Client::builder()
            // reqwest cannot know which arbitrary headers carry credentials.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(config.timeout)
            .build()
            .map_err(|err| AdjudicateError::Transport(describe_transport(&err)))?;
        Ok(Self {
            config,
            client,
            signals: RetrySignals::default(),
            maintenance: Mutex::new(Vec::new()),
        })
    }

    /// Attach externally visible cancel/consent flags polled during the
    /// rate-limit back-off. Without this the client uses an internal set that
    /// nothing else can flip.
    pub fn with_retry_signals(mut self, signals: RetrySignals) -> Self {
        self.signals = signals;
        self
    }

    /// A handle to this client's live retry flags.
    pub fn retry_signals(&self) -> RetrySignals {
        self.signals.clone()
    }

    pub fn config(&self) -> &LlmConfig {
        &self.config
    }

    /// How many candidates to send per request.
    pub fn batch_size(&self) -> usize {
        self.config.batch_size
    }

    /// Send one free-form prompt and return the assistant's text.
    ///
    /// Used by the in-app assistant tab. Only what the caller passes is sent;
    /// no scan data or paths are attached here.
    pub fn complete(&self, system: &str, user: &str) -> Result<String, AdjudicateError> {
        self.complete_once(system, user, false)
    }

    /// Directory explanations and routine drafts have JSON prompts and their
    /// own strict parsers. Preserve their existing Chat and Messages requests.
    pub fn complete_json(&self, system: &str, user: &str) -> Result<String, AdjudicateError> {
        self.complete_once(system, user, self.config.protocol == Protocol::Responses)
    }

    fn complete_once(
        &self,
        system: &str,
        user: &str,
        json_mode: bool,
    ) -> Result<String, AdjudicateError> {
        let response = self
            .request(system, user, json_mode)?
            .send()
            .map_err(|err| AdjudicateError::Transport(describe_transport(&err)))?;
        if !response.status().is_success() {
            return Err(AdjudicateError::Transport(format!(
                "HTTP {}",
                response.status().as_u16()
            )));
        }
        let text = response
            .text()
            .map_err(|err| AdjudicateError::Transport(describe_transport(&err)))?;
        self.extract(&text)
    }

    fn request(
        &self,
        system: &str,
        user: &str,
        json_mode: bool,
    ) -> Result<reqwest::blocking::RequestBuilder, AdjudicateError> {
        use serde_json::json;
        if !self.signals.consent_granted() {
            return Err(AdjudicateError::NotConfigured(
                "remote consent withdrawn".into(),
            ));
        }
        if self.signals.cancelled() {
            return Err(AdjudicateError::Cancelled);
        }
        let config = &self.config;
        let request = self.client.post(&config.endpoint);
        let mut request = if let Some(headers) = &config.custom_headers {
            request.headers(headers.clone())
        } else if config.protocol == Protocol::Anthropic {
            let mut key = HeaderValue::from_str(&config.api_key)
                .map_err(|_| AdjudicateError::NotConfigured("invalid API key".into()))?;
            key.set_sensitive(true);
            request.header("x-api-key", key)
        } else {
            request.bearer_auth(&config.api_key)
        };
        let mut body = match config.protocol {
            Protocol::OpenAi => json!({
                "model": config.model,
                "messages": [
                    { "role": "system", "content": system },
                    { "role": "user", "content": user },
                ],
                "temperature": if json_mode { json!(0) } else { json!(0.3) },
            }),
            Protocol::Responses => json!({
                "model": config.model, "instructions": system, "input": user, "store": false,
            }),
            Protocol::Anthropic => {
                request = request.header("anthropic-version", "2023-06-01");
                json!({
                    "model": config.model, "max_tokens": if json_mode { 4096 } else { 2048 },
                    "system": system, "messages": [{ "role": "user", "content": user }],
                })
            }
        };
        if json_mode {
            match config.protocol {
                Protocol::OpenAi => body["response_format"] = json!({"type": "json_object"}),
                Protocol::Responses => body["text"] = json!({"format": {"type": "json_object"}}),
                Protocol::Anthropic => {} // Prompt-only JSON contract for Messages.
            }
        }
        Ok(request.json(&body))
    }

    fn extract(&self, text: &str) -> Result<String, AdjudicateError> {
        let content = match self.config.protocol {
            Protocol::OpenAi => extract_content(text),
            Protocol::Responses => extract_responses(text),
            Protocol::Anthropic => extract_anthropic_content(text),
        }?;
        // A gateway may echo credentials even inside a successful reply.
        // Avoid matching short labels (e.g. a platform name) inside prose.
        let echoed = |value: &str| {
            let value = value.trim();
            let value = value.strip_prefix("Bearer ").unwrap_or(value);
            !value.is_empty()
                && (content.trim() == value || (value.len() >= 8 && content.contains(value)))
        };
        if echoed(&self.config.api_key)
            || self
                .config
                .custom_headers
                .iter()
                .flat_map(|h| h.values())
                .filter_map(|value| std::str::from_utf8(value.as_bytes()).ok())
                .any(echoed)
        {
            return Err(AdjudicateError::Response("unsafe reply".into()));
        }
        Ok(content)
    }

    /// Send `batch` in sub-batches and validate every answer.
    fn request_batch(
        &self,
        batch: &[Candidate],
        guardrails: &Guardrails,
        now_ms: i64,
        context: Option<&ScanContext>,
    ) -> Result<Vec<Verdict>, AdjudicateError> {
        // Rate limits are not a failed analysis: wait and retry.
        let mut attempt = 1usize;
        loop {
            match self.request_batch_once(batch, guardrails, now_ms, context) {
                Ok(verdicts) => return Ok(verdicts),
                Err(Retry::RateLimited(wait_ms)) if attempt < MAX_RETRY_ATTEMPTS => {
                    attempt += 1;
                    // The wait can be cut short by cancellation or by consent
                    // withdrawal; a retry never proceeds on stale permission.
                    match self.wait_for_retry(wait_ms) {
                        WaitOutcome::Elapsed => {}
                        WaitOutcome::Cancelled => return Err(AdjudicateError::Cancelled),
                        WaitOutcome::ConsentWithdrawn => {
                            return Err(AdjudicateError::NotConfigured(
                                "remote consent withdrawn during retry".to_string(),
                            ))
                        }
                    }
                }
                Err(Retry::RateLimited(_)) => {
                    return Err(AdjudicateError::Transport(
                        "rate limit persisted after retries".to_string(),
                    ))
                }
                Err(Retry::Fatal(message)) => return Err(AdjudicateError::Transport(message)),
            }
        }
    }

    /// Sleep up to `wait_ms` in short slices, polling the live cancel/consent
    /// flags so interruption latency is bounded by one slice.
    fn wait_for_retry(&self, wait_ms: u64) -> WaitOutcome {
        /// Poll this often; cancellation is observed within this long.
        const POLL_SLICE: Duration = Duration::from_millis(200);
        let mut remaining = wait_ms;
        loop {
            if self.signals.cancelled() {
                return WaitOutcome::Cancelled;
            }
            if !self.signals.consent_granted() {
                return WaitOutcome::ConsentWithdrawn;
            }
            if remaining == 0 {
                return WaitOutcome::Elapsed;
            }
            let step = remaining.min(POLL_SLICE.as_millis() as u64);
            std::thread::sleep(Duration::from_millis(step));
            remaining -= step;
        }
    }

    /// One attempt at a batch.
    fn request_batch_once(
        &self,
        batch: &[Candidate],
        guardrails: &Guardrails,
        now_ms: i64,
        context: Option<&ScanContext>,
    ) -> Result<Vec<Verdict>, Retry> {
        let (system, user) =
            prompt::build_at_with_context(batch, &self.config.language, now_ms, context);
        let response = self
            .request(&system, &user, true)
            .map_err(|err| Retry::Fatal(err.to_string()))?
            .send()
            .map_err(|err| Retry::Fatal(describe_transport(&err)))?;

        let status = response.status();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_retry_after);
        let text = response
            .text()
            .map_err(|err| Retry::Fatal(describe_transport(&err)))?;
        if !status.is_success() {
            let code = status.as_u16();
            let lower = text.to_ascii_lowercase();
            let mentions_quota = ["rate limit", "rate_limit", "quota", "too many requests"]
                .iter()
                .any(|needle| lower.contains(needle));
            if code == 429 || code == 503 || mentions_quota {
                return Err(Retry::RateLimited(
                    retry_after.unwrap_or(DEFAULT_RETRY_WAIT_MS),
                ));
            }
            return Err(Retry::Fatal(format!("HTTP {code}")));
        }

        let content = self
            .extract(&text)
            .map_err(|err| Retry::Fatal(err.to_string()))?;
        let (raw, maintenance) = parse_raw_response(&content)
            .map_err(|_| Retry::Fatal("invalid verdict JSON".into()))?;
        let hints: Vec<sift_apps::MaintenanceHint> = maintenance
            .iter()
            .filter_map(|raw| sanitize_maintenance(raw, now_ms))
            .collect();
        if !hints.is_empty() {
            self.maintenance.lock().unwrap().extend(hints);
        }
        Ok(apply_remote_verdicts(
            batch,
            &raw,
            guardrails,
            now_ms,
            &self.config.provider,
        ))
    }
}

/// Outcome of one request attempt.
enum Retry {
    /// Provider asked to slow down; back-off in milliseconds.
    RateLimited(u64),
    /// A non-rate-limit failure.
    Fatal(String),
}

/// Half an hour, the mandated default back-off for token/rate-limit problems.
const DEFAULT_RETRY_WAIT_MS: u64 = 30 * 60 * 1000;

/// Parse a `Retry-After` value: HTTP-date or delta-seconds. Only a bounded
/// delta-seconds value is accepted; an HTTP date is ignored here rather than
/// trusted with clock math.
fn parse_retry_after(value: &str) -> Option<u64> {
    let secs: u64 = value.trim().parse().ok()?;
    // Cap a single wait at 1 h so a header typo cannot park the app for days.
    Some(secs.clamp(1, 3600) * 1000)
}

// Never forward URLs, request headers, response bodies or nested transport errors.
fn describe_transport(err: &reqwest::Error) -> String {
    if err.is_timeout() {
        "request failed [timeout]"
    } else if err.is_connect() {
        "request failed [connect]"
    } else {
        "request failed"
    }
    .into()
}

impl RemoteAdjudicator for OpenAiCompatibleAdjudicator {
    fn provider(&self) -> &str {
        &self.config.provider
    }

    fn adjudicate_remote(
        &self,
        batch: &[Candidate],
        guardrails: &Guardrails,
        now_ms: i64,
    ) -> Result<Vec<Verdict>, AdjudicateError> {
        self.adjudicate_remote_with_context(batch, guardrails, now_ms, None)
    }

    fn adjudicate_remote_with_context(
        &self,
        batch: &[Candidate],
        guardrails: &Guardrails,
        now_ms: i64,
        context: Option<&ScanContext>,
    ) -> Result<Vec<Verdict>, AdjudicateError> {
        let mut out = Vec::with_capacity(batch.len());
        for chunk in batch.chunks(self.config.batch_size.max(1)) {
            out.extend(self.request_batch(chunk, guardrails, now_ms, context)?);
        }
        Ok(out)
    }

    fn take_maintenance_hints(&self) -> Vec<sift_apps::MaintenanceHint> {
        std::mem::take(&mut *self.maintenance.lock().unwrap())
    }
}

/// Responses may place reasoning before the message. Never treat reasoning,
/// tool calls, a refusal, or a partial answer as a verdict.
fn extract_responses(body: &str) -> Result<String, AdjudicateError> {
    let invalid = || AdjudicateError::Response("invalid or incomplete Responses reply".into());
    let reply: serde_json::Value = serde_json::from_str(body).map_err(|_| invalid())?;
    let incomplete = |item: &serde_json::Value| {
        item.get("status")
            .is_some_and(|status| status != "completed")
    };
    if incomplete(&reply) || !reply["error"].is_null() || !reply["incomplete_details"].is_null() {
        return Err(invalid());
    }
    let mut parts = Vec::new();
    for item in reply["output"].as_array().ok_or_else(invalid)? {
        if item["type"] == "reasoning" {
            continue;
        }
        if item["type"] != "message"
            || incomplete(item)
            || item.get("role").is_some_and(|role| role != "assistant")
        {
            return Err(invalid());
        }
        for block in item["content"].as_array().ok_or_else(invalid)? {
            if block["type"] != "output_text" {
                return Err(invalid());
            }
            parts.push(block["text"].as_str().ok_or_else(invalid)?);
        }
    }
    let text = parts.join("\n");
    if text.trim().is_empty() {
        return Err(invalid());
    }
    Ok(text)
}

/// Pull the assistant message text out of a chat-completions reply.
fn extract_content(body: &str) -> Result<String, AdjudicateError> {
    #[derive(serde::Deserialize)]
    struct Reply {
        choices: Vec<Choice>,
    }
    #[derive(serde::Deserialize)]
    struct Choice {
        message: Message,
    }
    #[derive(serde::Deserialize)]
    struct Message {
        content: String,
    }

    let reply: Reply = serde_json::from_str(body)
        .map_err(|_| AdjudicateError::Response("unrecognised reply".into()))?;
    reply
        .choices
        .into_iter()
        .next()
        .map(|choice| choice.message.content)
        .ok_or_else(|| AdjudicateError::Response("reply contained no choices".to_string()))
}

/// Extract the text blocks of an Anthropic `/v1/messages` reply.
fn extract_anthropic_content(body: &str) -> Result<String, AdjudicateError> {
    #[derive(serde::Deserialize)]
    struct Reply {
        content: Vec<Block>,
    }
    #[derive(serde::Deserialize)]
    struct Block {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        text: String,
    }

    let reply: Reply = serde_json::from_str(body)
        .map_err(|_| AdjudicateError::Response("unrecognised reply".into()))?;
    let text = reply
        .content
        .into_iter()
        .filter(|block| block.kind == "text")
        .map(|block| block.text)
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        return Err(AdjudicateError::Response(
            "reply contained no text".to_string(),
        ));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidate::{CandidateKind, Evidence};
    use crate::reason::{Safety, VerdictSource};
    use sift_core::{ByteSize, NodeKey};
    use std::path::PathBuf;

    fn candidate(kind: CandidateKind, rule: &str, display: &str, age_days: i64) -> Candidate {
        let mut candidate = Candidate::new(
            NodeKey::from_bytes(rule.as_bytes()),
            // A real absolute path that must never appear in the payload.
            PathBuf::from("/Users/realuser/秘密/project").join(display),
            display,
            display,
            false,
            ByteSize::new(1 << 30, 1 << 30),
            86_400_000 * age_days,
            kind,
        );
        candidate.evidence.push(Evidence::new(rule, "detail.x"));
        candidate
    }

    #[test]
    fn configuration_requires_consent() {
        let config = LlmConfig::new("ark", "https://example.test/v1/chat", "m", "key");
        assert!(!config.is_usable(), "no consent yet");
        let config = config.with_consent();
        assert!(config.is_usable());
        // Constructing without consent is refused outright.
        let without = LlmConfig::new("ark", "https://example.test/v1/chat", "m", "key");
        assert!(OpenAiCompatibleAdjudicator::new(without).is_err());
    }

    #[test]
    fn incomplete_configuration_is_refused() {
        let config = LlmConfig::new("ark", "", "m", "key").with_consent();
        assert!(!config.is_usable());
        assert!(OpenAiCompatibleAdjudicator::new(config).is_err());
    }

    #[test]
    fn prompt_contains_only_redacted_paths() {
        let batch = vec![candidate(
            CandidateKind::StaleLargeFile,
            "file.stale_large",
            "~/Downloads/old.iso",
            400,
        )];
        let (system, user) = build_prompt_at(&batch, "zh", 86_400_000 * 500);

        assert!(system.contains("review"));
        assert!(system.contains("zh"));
        assert!(user.contains("~/Downloads/old.iso"));
        assert!(user.contains("staleLargeFile"));
        assert!(user.contains("100"), "age should be computed: {user}");

        // The privacy property: no absolute path, no user name, no home dir.
        for leak in ["/Users/", "realuser", "秘密", "/Users/realuser"] {
            assert!(!user.contains(leak), "payload leaked {leak:?}: {user}");
            assert!(!system.contains(leak));
        }
    }

    #[test]
    fn prompt_payload_is_valid_json_with_the_expected_fields() {
        let batch = vec![
            candidate(
                CandidateKind::Archive {
                    extension: "zip".into(),
                },
                "file.archive",
                "~/a.zip",
                10,
            ),
            candidate(
                CandidateKind::StaleLargeFile,
                "file.stale_large",
                "~/b.iso",
                20,
            ),
        ];
        let (system, user) = build_prompt_at(&batch, "en", 86_400_000 * 30);
        // The prompt contract must agree with the `response_format: json_object`
        // sent in request_batch_once: a bare-array instruction plus a
        // json_object response mode is the contradiction this test guards.
        assert!(
            system.contains("verdicts"),
            "prompt must ask for a verdicts object: {system}"
        );
        let json = user
            .split_once('\n')
            .map(|(_, rest)| rest)
            .unwrap_or(user.as_str());
        let parsed: Vec<serde_json::Value> = serde_json::from_str(json.trim()).expect("valid JSON");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["entry_type"], "file");
        assert_eq!(parsed[0]["family"], "archive");
        assert_eq!(parsed[1]["age_days"], 10);
        assert!(parsed[0]["signals"].as_array().unwrap().len() == 1);
        // The id must be the stable key the answer has to quote back.
        assert!(parsed[0]["id"].as_str().unwrap().starts_with("n-"));
    }

    fn mock(status: u16, body: &str) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = body.to_owned();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let read = stream.read(&mut chunk).unwrap();
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..read]);
                if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                    let header_end = pos + 4;
                    let headers = String::from_utf8_lossy(&raw[..header_end]).to_ascii_lowercase();
                    let length = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if raw.len() >= header_end + length {
                        break;
                    }
                }
            }
            let response = format!(
                "HTTP/1.1 {status} mock\r\nretry-after: 2\r\nlocation: /redirect\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&raw).to_string()
        });

        (addr.to_string(), server)
    }

    #[test]
    fn anthropic_complete_uses_the_messages_api() {
        let (addr, server) = mock(200, r#"{"content":[{"type":"text","text":"pong"}]}"#);
        let config = LlmConfig::new(
            "anthropic",
            format!("http://{addr}/v1/messages"),
            "claude-test",
            "sk-ant-test",
        )
        .with_consent()
        .with_protocol(Protocol::Anthropic);
        let client = OpenAiCompatibleAdjudicator::new(config).unwrap();
        assert_eq!(client.complete("be brief", "hello").unwrap(), "pong");

        let request = server.join().unwrap();
        assert!(request.starts_with("POST /v1/messages"), "{request}");
        let lower = request.to_ascii_lowercase();
        assert!(lower.contains("x-api-key: sk-ant-test"), "{request}");
        assert!(lower.contains("anthropic-version: 2023-06-01"), "{request}");
        assert!(request.contains("\"system\":\"be brief\""), "{request}");
        assert!(request.contains("\"max_tokens\""), "{request}");
    }

    #[test]
    fn a_slow_endpoint_is_reported_as_a_timeout() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            // Accept and never answer, so the client hits its own timeout.
            // Bind to a name: `let _ =` would drop the stream immediately.
            let _connection = listener.accept();
            std::thread::sleep(std::time::Duration::from_millis(800));
        });

        let config = LlmConfig::new("test", format!("http://{addr}/v1/responses"), "m", "")
            .with_custom_headers([("X-User-Api-Key", "dummy-timeout")])
            .unwrap()
            .with_protocol(Protocol::Responses)
            .with_consent()
            .with_timeout(std::time::Duration::from_millis(200));
        let client = OpenAiCompatibleAdjudicator::new(config).unwrap();
        let error = client.complete("system", "hello").unwrap_err().to_string();
        assert!(error.contains("[timeout]"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn reply_extraction_reports_unusable_shapes() {
        let ok = r#"{"choices":[{"message":{"content":"[]"}}]}"#;
        assert_eq!(extract_content(ok).unwrap(), "[]");
        assert!(extract_content("{}").is_err());
        assert!(extract_content("not json").is_err());
        assert!(extract_content(r#"{"choices":[]}"#).is_err());
    }

    /// The end-to-end guardrail: a model answering `safe` for a family it may
    /// not authorize still yields `Review`, through the same code path the real
    /// client uses.
    #[test]
    fn a_model_cannot_authorize_structural_families_through_the_real_path() {
        use crate::adjudicate::RawVerdict;
        let trash = candidate(CandidateKind::Trash, "dir.trash", "~/.Trash", 0);
        let raw = vec![RawVerdict {
            id: trash.key.to_string(),
            safety: "safe".into(),
            confidence: 1.0,
            reason: "empty it".into(),
            impact: String::new(),
        }];
        let verdicts = apply_remote_verdicts(&[trash], &raw, &Guardrails::default(), 0, "remote");
        assert_eq!(verdicts[0].safety, Safety::Review);
        assert!(verdicts[0].source.is_model());
        assert_eq!(verdicts[0].source, VerdictSource::remote("remote"));
    }

    fn responses_config(addr: &str) -> LlmConfig {
        LlmConfig::new(
            "test",
            format!("http://{addr}/v1/responses"),
            "model",
            "dummy-ignored",
        )
        .with_protocol(Protocol::Responses)
        .with_custom_headers([
            ("Byted-Authorization", "Bearer dummy-token"),
            ("X-User-Api-Key", "dummy-key"),
            ("X-User-Platform", "ark"),
        ])
        .unwrap()
    }

    fn responses_reply(text: &str) -> String {
        serde_json::json!({"status":"completed","output":[
            {"type":"reasoning"},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}
        ]})
        .to_string()
    }

    #[test]
    fn headers_are_validated_and_debug_output_is_safe() {
        for name in [
            "",
            "a b",
            "bad:",
            "a\r\nb",
            " Host",
            "HOST",
            "Content-Length",
            "Connection",
            "Transfer-Encoding",
            "TE",
            "Proxy-Authorization",
            "Trailer",
            "Upgrade",
            "Content-Type",
            "Content-Encoding",
            "keep-alive",
            "Expect",
        ] {
            let err = custom_headers([(name, "dummy-secret")]).unwrap_err();
            assert!(!err.to_string().contains("dummy"));
        }
        for value in [
            "",
            " ",
            "dummy\r",
            "\ndummy",
            "dummy\t",
            "dummy\0",
            "dummy\u{2028}",
        ] {
            assert!(custom_headers([("x-key", value)]).is_err());
        }
        assert!(custom_headers([("Authorization", "one"), ("AUTHORIZATION", "two")]).is_err());
        assert!(custom_headers([]).is_err());
        assert!(OpenAiCompatibleAdjudicator::new(
            responses_config("example.invalid").with_consent()
        )
        .is_err());
        let fields = custom_headers([("X-User", "Bearer dummy-value +/=中文")]).unwrap();
        assert!(fields["x-user"].is_sensitive());
        assert!(!format!("{fields:?}").contains("dummy"));
        assert!(!format!("{:?}", responses_config("localhost")).contains("dummy"));
    }

    #[test]
    fn custom_auth_never_sends_without_consent() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let config = responses_config(&listener.local_addr().unwrap().to_string());
        assert!(OpenAiCompatibleAdjudicator::new(config.clone()).is_err());
        let client = OpenAiCompatibleAdjudicator::new(config.with_consent()).unwrap();
        client.retry_signals().withdraw_consent();
        assert!(client.complete("system", "hello").is_err());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn responses_adjudication_uses_custom_headers_and_redacted_json() {
        let item = candidate(
            CandidateKind::StaleLargeFile,
            "file.stale_large",
            "~/old.iso",
            120,
        );
        let answer = serde_json::json!({"verdicts":[{"id":item.key.to_string(),"safety":"review",
            "reason":"check first","confidence":0.7,"impact":"unknown"}]})
        .to_string();
        let (addr, server) = mock(200, &responses_reply(&answer));
        let client =
            OpenAiCompatibleAdjudicator::new(responses_config(&addr).with_consent()).unwrap();
        let results = client
            .adjudicate_remote(&[item], &Guardrails::default(), 0)
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].safety, Safety::Review);
        let request = server.join().unwrap();
        let (head, body) = request.split_once("\r\n\r\n").unwrap();
        let head = head.to_ascii_lowercase();
        assert!(head.starts_with("post /v1/responses "));
        assert!(head.contains("\r\nbyted-authorization: bearer dummy-token\r\n"));
        assert!(head.contains("\r\nx-user-api-key: dummy-key\r\n"));
        assert!(head.contains("\r\nx-user-platform: ark\r\n"));
        assert!(!head.contains("\r\nauthorization:"));
        assert!(!request.contains("dummy-ignored"));
        assert!(!body.contains("dummy") && !body.contains("realuser"));
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["model"], "model");
        assert_eq!(body["store"], false);
        assert!(body["input"].as_str().unwrap().contains("~/old.iso"));
        assert!(body["instructions"].as_str().unwrap().contains("verdicts"));
        assert_eq!(body["text"]["format"]["type"], "json_object");
        assert!(body.get("messages").is_none());
    }

    #[test]
    fn explicit_authorization_is_sent_once_and_chat_is_compatible() {
        for custom in [false, true] {
            let (addr, server) = mock(200, r#"{"choices":[{"message":{"content":"pong"}}]}"#);
            let mut config = LlmConfig::new(
                "test",
                format!("http://{addr}/chat/completions"),
                "model",
                "dummy-legacy",
            )
            .with_consent();
            if custom {
                config = config
                    .with_custom_headers([("Authorization", "Basic dummy-custom")])
                    .unwrap();
            }
            let client = OpenAiCompatibleAdjudicator::new(config).unwrap();
            assert_eq!(client.complete("sys", "ping").unwrap(), "pong");
            let request = server.join().unwrap();
            let (head, body) = request.split_once("\r\n\r\n").unwrap();
            let head = head.to_ascii_lowercase();
            assert_eq!(head.matches("\r\nauthorization:").count(), 1);
            assert!(head.contains(if custom {
                "authorization: basic dummy-custom"
            } else {
                "authorization: bearer dummy-legacy"
            }));
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(body["messages"][1]["content"], "ping");
        }
    }

    #[test]
    fn responses_reject_failures_without_disclosing_replies_or_following_redirects() {
        for (code, body) in [
            (401, "dummy-token".to_owned()),
            (307, "dummy-key".to_owned()),
            (200, "not json dummy-token".to_owned()),
            (200, responses_reply("echo dummy-token")),
            (
                200,
                responses_reply("partial").replace("completed", "incomplete"),
            ),
            (200, responses_reply("no").replace("output_text", "refusal")),
            (200, r#"{"error":{"message":"dummy-key"}}"#.to_owned()),
            (200, responses_reply("")),
        ] {
            let (addr, server) = mock(code, &body);
            let client =
                OpenAiCompatibleAdjudicator::new(responses_config(&addr).with_consent()).unwrap();
            let error = client.complete("sys", "ping").unwrap_err().to_string();
            assert!(!error.contains("dummy") && !error.contains(&addr));
            if code != 200 {
                assert!(error.contains(&format!("HTTP {code}")));
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn responses_json_completion_supports_key_auth() {
        let (addr, server) = mock(200, &responses_reply("{}"));
        let config = LlmConfig::new("test", format!("http://{addr}/responses"), "m", "dummy-key")
            .with_consent()
            .with_protocol(Protocol::Responses);
        let client = OpenAiCompatibleAdjudicator::new(config).unwrap();
        assert_eq!(
            client.complete_json("reply with JSON", "ping").unwrap(),
            "{}"
        );
        let request = server.join().unwrap();
        let (head, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(head
            .to_ascii_lowercase()
            .contains("authorization: bearer dummy-key"));
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["text"]["format"]["type"], "json_object");
        assert!(body.get("response_format").is_none());
    }

    #[test]
    fn responses_free_form_and_batch_failures_are_distinct() {
        let (addr, server) = mock(200, &responses_reply("pong"));
        let client =
            OpenAiCompatibleAdjudicator::new(responses_config(&addr).with_consent()).unwrap();
        assert_eq!(client.complete("sys", "ping").unwrap(), "pong");
        let request = server.join().unwrap();
        let body: serde_json::Value =
            serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["input"], "ping");
        assert_eq!(body["instructions"], "sys");
        assert!(body.get("text").is_none());
        for code in [429, 503, 400, 200] {
            let (addr, server) = mock(code, &responses_reply("dummy-invalid"));
            let client =
                OpenAiCompatibleAdjudicator::new(responses_config(&addr).with_consent()).unwrap();
            let outcome = client.request_batch_once(&[], &Guardrails::default(), 0, None);
            match code {
                429 | 503 => assert!(matches!(outcome, Err(Retry::RateLimited(2000)))),
                _ => assert!(
                    matches!(outcome, Err(Retry::Fatal(message)) if !message.contains("dummy"))
                ),
            }
            server.join().unwrap();
        }
    }

    fn new_test_client() -> OpenAiCompatibleAdjudicator {
        let config =
            LlmConfig::new("ark", "https://example.test/v1/chat", "m", "key").with_consent();
        OpenAiCompatibleAdjudicator::new(config).unwrap()
    }

    #[test]
    fn changes_to_live_consent_interrupt_backoff() {
        let granted = Arc::new(AtomicBool::new(true));
        let current = granted.clone();
        let signals = RetrySignals::default()
            .with_consent_check(move || current.load(std::sync::atomic::Ordering::SeqCst));
        let client = new_test_client().with_retry_signals(signals);
        granted.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            client.wait_for_retry(60_000),
            WaitOutcome::ConsentWithdrawn
        ));
        assert!(client.request("test", "test", true).is_err());
    }

    #[test]
    fn retry_wait_returns_elapsed_for_an_uninterrupted_backoff() {
        let adjudicator = new_test_client();
        assert!(matches!(
            adjudicator.wait_for_retry(10),
            WaitOutcome::Elapsed
        ));
    }

    #[test]
    fn retry_wait_is_interruptible_and_rechecks_consent() {
        // A minute-long back-off must end within milliseconds when the cancel
        // flag flips, rather than sleeping the full wait.
        let adjudicator = new_test_client();
        let signals = adjudicator.retry_signals();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            signals.cancel();
        });
        let started = std::time::Instant::now();
        assert!(matches!(
            adjudicator.wait_for_retry(60_000),
            WaitOutcome::Cancelled
        ));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cancel must cut the wait short"
        );
        handle.join().unwrap();

        // Withdrawing consent while asleep ends it with the consent outcome.
        let adjudicator = new_test_client();
        let signals = adjudicator.retry_signals();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            signals.withdraw_consent();
        });
        assert!(matches!(
            adjudicator.wait_for_retry(60_000),
            WaitOutcome::ConsentWithdrawn
        ));
        handle.join().unwrap();
    }
}
