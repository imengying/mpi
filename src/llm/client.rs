//! HTTP plumbing shared by both providers: streaming turns and streaming auxiliary summaries.
//!
//! SSE framing is parsed by hand: both providers send `data:` lines that feed straight
//! into the provider-specific assemblers.

use std::time::Duration;

use super::{Api, Delta, LlmError, Request, StopReason, anthropic, responses};
use crate::config::Provider;

fn transport_detail(error: reqwest::Error) -> String {
    use std::error::Error;
    // Request URLs can contain credentials or query secrets. Keep only the error chain.
    let error = error.without_url();
    let mut parts = vec![error.to_string()];
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if parts.last() != Some(&text) {
            parts.push(text);
        }
        source = cause.source();
    }
    parts.join(" -> ")
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
}

const DEFAULT_REQUEST_RETRIES: u32 = 5;
const DEFAULT_STREAM_RETRIES: u32 = 2;
const DEFAULT_STREAM_IDLE_TIMEOUT_MS: u64 = 300_000;

/// Ceiling on a buffered response body, and on a single SSE frame.
///
/// The two limits exist for the same reason: a gateway that answers a request with a huge
/// body (a proxied HTML error page, a runaway tool payload) must not be able to fill memory
/// before anything looks at it. Sized far above a legitimate answer.
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// What an error body is allowed to occupy. An error is a sentence, not a document, and the
/// only part of it that reaches the user is `describe_error`'s summary.
const MAX_ERROR_BYTES: usize = 64 * 1024;

/// The message a runaway frame produces. One constructor so the limit and the number in the
/// text cannot disagree.
fn frame_too_large() -> LlmError {
    LlmError::Decode(format!(
        "SSE 单帧超过 {} MiB",
        MAX_RESPONSE_BYTES / (1024 * 1024)
    ))
}

/// The first wait, doubling per attempt: 0.5s, 1s, 2s, 4s, 8s. About 15s of patience.
///
/// Under `cfg(test)` it is a millisecond, so a test that exhausts the budget — or proves a
/// `Retry-After` is honoured — does not spend fifteen seconds proving it. The shape of the
/// backoff is asserted directly, on an explicit base.
#[cfg(not(test))]
const RETRY_BASE_DELAY: Duration = Duration::from_millis(500);
#[cfg(test)]
const RETRY_BASE_DELAY: Duration = Duration::from_millis(1);

/// A ceiling on any single wait, including one a server asked for with `Retry-After`.
///
/// A header is a number a server chose; without a ceiling, `Retry-After: 86400` would park
/// the session for a day with nothing on screen but a notice. Past a minute, failing is the
/// more useful answer: the user can decide, and the request can be sent again by typing.
const RETRY_MAX_DELAY: Duration = Duration::from_secs(60);

/// Whether a failed attempt may be sent again, and how long to wait first.
enum Retry {
    /// The request will fail the same way again: a bad request, a bad key, a bad model.
    Never,
    /// Worth another try. `Duration::ZERO` means "as soon as the backoff allows".
    After(Duration),
    StreamAfter(Duration),
}

/// How one attempt ended.
enum Attempt {
    /// The round trip finished — including a stream that broke after delivering text, which
    /// comes back as a completion carrying the error rather than as a failure.
    Finished(super::Completion),
    /// Nothing usable came of it.
    Failed { error: LlmError, retry: Retry },
}

/// The wait before retry number `attempt` (1-based).
///
/// Doubling from [`RETRY_BASE_DELAY`], with no jitter: the client is one session on one
/// machine, so there is no thundering herd to spread out, and a predictable delay is easier
/// to reason about when a run feels slow.
fn retry_delay(base: Duration, attempt: u32) -> Duration {
    base.saturating_mul(1u32 << (attempt - 1).min(8))
        .min(RETRY_MAX_DELAY)
}

/// Whether a status is worth retrying, and what the server asked us to wait.
///
/// Only the 5xx family is retried, and 529 (Anthropic's "overloaded") with it — those say
/// the server had trouble with *this* attempt. 429 does not: it says the account has spent
/// its allowance, and waiting out that allowance is the user's call, not something to do on
/// their behalf while the session sits there for up to five minutes. So a rate limit ends the
/// turn and is reported; the request is not lost, and pressing Enter sends it again.
///
/// Every other 4xx is a statement about the request itself, and resending it would spend the
/// budget to produce the same refusal.
fn retry_for_status(status: u16, retry_after: Option<Duration>) -> Retry {
    if !(500..600).contains(&status) {
        return Retry::Never;
    }
    Retry::After(retry_after.unwrap_or(Duration::ZERO).min(RETRY_MAX_DELAY))
}

/// The `Retry-After` header, in the only form providers send it: whole seconds.
///
/// The HTTP-date form is legal and unused in practice; anything that is not a number is
/// ignored, which falls back to the backoff. A wrong guess here costs a few hundred
/// milliseconds, so parsing it loosely is better than failing the request over it.
fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    let value = response.headers().get(reqwest::header::RETRY_AFTER)?;
    parse_retry_after(value.to_str().ok()?)
}

/// Split out because a `Response` cannot be built in a test, and this is the half that
/// decides what the number means.
fn parse_retry_after(value: &str) -> Option<Duration> {
    Some(Duration::from_secs(value.trim().parse::<u64>().ok()?))
}

/// One decoded SSE frame, ready to be handed to the matching assembler.
enum Frame {
    Anthropic(Box<anthropic::StreamEvent>),
    Responses(Box<responses::StreamEvent>),
}

#[derive(Default)]
/// One accumulator per protocol, only one of which the request actually uses.
///
/// Held together rather than selected by `Api` because a frame is decoded before it is
/// attributed: `Frame` carries the protocol it was parsed as, and the matching field is the
/// one that consumes it. Both protocols share the read loop, framing and timeout handling.
///
/// They are not merged into one type despite the resemblance: see the note in `llm/mod.rs`.
struct Assemblers {
    terminal: bool,
    anthropic: anthropic::Assembler,
    responses: responses::Assembler,
}

impl Assemblers {
    fn finish(self, api: Api) -> super::Completion {
        match api {
            Api::AnthropicMessages => self.anthropic.finish_stream(),
            Api::OpenAiResponses => self.responses.finish_stream(),
        }
    }
}

/// Which body/parser pair a provider uses. Read once per request so the dispatch is a
/// single match rather than a string comparison scattered through the call.
fn api_of(provider: &Provider) -> Result<Api, LlmError> {
    provider
        .api()
        .ok_or_else(|| LlmError::UnknownApi(provider.name.clone(), provider.api.clone()))
}

impl Client {
    #[cfg(test)]
    pub(crate) fn local_test_client() -> Self {
        Self {
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
        }
    }

    pub fn new() -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            // Long generations: time out the connect and the gaps between chunks, never
            // the whole response.
            .connect_timeout(std::time::Duration::from_secs(20))
            .build()?;
        Ok(Client { http })
    }

    fn api_key(provider: &Provider) -> Result<String, LlmError> {
        provider
            .api_key()
            .ok_or_else(|| LlmError::MissingKey(provider.name.clone()))
    }

    /// Stream one assistant turn, invoking `on_delta` for every token.
    ///
    /// Thinking is a transient preview. A retry replaces it, but never repeats an answer.
    pub async fn stream(
        &self,
        req: &Request<'_>,
        on_delta: &mut dyn FnMut(Delta),
    ) -> Result<super::Completion, LlmError> {
        super::validate_tool_history(req.messages)?;
        let api = api_of(req.provider)?;
        match api {
            Api::AnthropicMessages => {
                let body = anthropic::build_request(req);
                self.stream_body(req, api, &body, false, on_delta).await
            }
            Api::OpenAiResponses => {
                let body = responses::build_request(req, true);
                self.stream_body(req, api, &body, false, on_delta).await
            }
        }
    }

    /// Auxiliary completion with its own routing identity and tools disabled.
    ///
    /// Streams over SSE just like normal turns so gateways and proxies can flush HTTP 200
    /// headers and `: keep-alive` comments during long-context prefill instead of hitting a
    /// response-header timeout. Nothing is rendered to the terminal, so mid-stream transport
    /// drops may retry within `stream_max_retries`.
    pub async fn complete(&self, req: &Request<'_>) -> Result<super::Completion, LlmError> {
        super::validate_tool_history(req.messages)?;
        let api = api_of(req.provider)?;
        let body = summary_request_body(req)?;
        self.stream_body(req, api, &body, true, &mut |_| {}).await
    }

    async fn stream_body<T: serde::Serialize>(
        &self,
        req: &Request<'_>,
        api: Api,
        body: &T,
        allow_midstream_retry: bool,
        on_delta: &mut dyn FnMut(Delta),
    ) -> Result<super::Completion, LlmError> {
        let provider = req.provider;
        let api_key = Self::api_key(provider)?;
        let mut request_attempts = 0u32;
        let mut stream_attempts = 0u32;
        loop {
            let (error, mut delay, attempts, limit) = match self
                .attempt(
                    req,
                    provider,
                    api,
                    &api_key,
                    body,
                    allow_midstream_retry,
                    on_delta,
                )
                .await
            {
                Attempt::Finished(completion) => return Ok(completion),
                Attempt::Failed { error, retry } => match retry {
                    Retry::Never => return Err(error),
                    Retry::After(delay) => (
                        error,
                        delay,
                        &mut request_attempts,
                        provider
                            .request_max_retries
                            .unwrap_or(DEFAULT_REQUEST_RETRIES),
                    ),
                    Retry::StreamAfter(delay) => (
                        error,
                        delay,
                        &mut stream_attempts,
                        provider
                            .stream_max_retries
                            .unwrap_or(DEFAULT_STREAM_RETRIES),
                    ),
                },
            };
            if *attempts >= limit {
                return Err(error);
            }
            *attempts += 1;
            // The server's own `Retry-After` wins when it asks for longer than the backoff
            // would; a shorter one does not make us ignore the backoff.
            let scheduled = retry_delay(RETRY_BASE_DELAY, *attempts);
            if delay < scheduled {
                delay = scheduled;
            }
            on_delta(Delta::Retry(super::RetryDiagnostic {
                attempt: *attempts,
                limit,
                delay_ms: delay.as_millis() as u64,
                kind: error.kind().into(),
                error: if api_key.is_empty() {
                    error.to_string()
                } else {
                    error.to_string().replace(&api_key, "[redacted]")
                },
            }));
            tokio::time::sleep(delay).await;
        }
    }

    /// Build a POST request with provider auth, protocol headers, and optional session affinity.
    fn post_request<T: serde::Serialize>(
        &self,
        req: &Request<'_>,
        api: Api,
        api_key: &str,
        body: &T,
    ) -> reqwest::RequestBuilder {
        let provider = req.provider;
        let compat = provider.compat(req.model);
        let url = match api {
            Api::AnthropicMessages => anthropic::endpoint(&provider.base_url),
            Api::OpenAiResponses => responses::endpoint(&provider.base_url),
        };
        let mut request = self.http.post(url).json(body);
        if api == Api::AnthropicMessages {
            for (name, value) in anthropic::headers(api_key, compat.supports_long_cache) {
                request = request.header(name, value);
            }
        } else {
            request = request.bearer_auth(api_key);
        }
        if compat.send_session_affinity {
            // Only meaningful behind a load balancer, but harmless elsewhere, and it
            // is what keeps a session pinned to the backend holding its cache.
            request = request
                .header("x-session-affinity", req.session_id)
                .header("x-session-id", req.session_id);
        }
        request
    }

    /// One request/response round trip, with no retry of its own.
    #[allow(clippy::too_many_arguments)]
    async fn attempt<T: serde::Serialize>(
        &self,
        req: &Request<'_>,
        provider: &crate::config::Provider,
        api: Api,
        api_key: &str,
        body: &T,
        allow_midstream_retry: bool,
        on_delta: &mut dyn FnMut(Delta),
    ) -> Attempt {
        let request = self.post_request(req, api, api_key, body);
        let idle = Duration::from_millis(
            provider
                .stream_idle_timeout_ms
                .unwrap_or(DEFAULT_STREAM_IDLE_TIMEOUT_MS),
        );
        let response = match tokio::time::timeout(idle, request.send()).await {
            Err(_) => {
                return Attempt::Failed {
                    error: LlmError::Transport("等待响应超时".into()),
                    retry: Retry::After(Duration::ZERO),
                };
            }
            Ok(result) => match result {
                Ok(response) => response,
                Err(err) => {
                    let builder_error = err.is_builder();
                    // Nothing left the client, or nothing came back: the same request can be sent
                    // again. Connect timeouts, resets and DNS failures are all here.
                    return Attempt::Failed {
                        error: LlmError::Transport(transport_detail(err)),
                        retry: if builder_error {
                            Retry::Never
                        } else {
                            Retry::After(Duration::ZERO)
                        },
                    };
                }
            },
        };
        let status = response.status();
        if !status.is_success() {
            let retry_after = retry_after(&response);
            let text = bounded_body(response, idle, MAX_ERROR_BYTES)
                .await
                .unwrap_or_else(|err| err.to_string());
            return Attempt::Failed {
                error: LlmError::Api {
                    status: status.as_u16(),
                    message: describe_error(&text),
                },
                retry: retry_for_status(status.as_u16(), retry_after),
            };
        }
        let mut buffer = Vec::new();
        let mut assemblers = Assemblers::default();
        // Where the reasoning payloads about to arrive were issued from. A signature has to
        // be checked against the provider and model before being replayed, and this is the
        // only place that knows both.
        assemblers
            .responses
            .issued_by(&provider.base_url, &req.model.id);
        assemblers
            .anthropic
            .issued_by(&provider.base_url, &req.model.id);
        let mut response = response;
        // `chunk()` is inherent on `Response`, so no extra stream-trait dependency is
        // needed just to read the body incrementally.
        //
        // An answer or a hosted search must not be repeated. Local calls are held
        // until the terminal event confirms the whole response.
        let mut can_retry = true;
        let mut interruption: Option<LlmError> = None;
        {
            let mut forward = |delta: Delta| {
                if !allow_midstream_retry
                    && (matches!(&delta, Delta::Text(text) if !text.trim().is_empty())
                        || matches!(delta, Delta::Notice(_)))
                {
                    can_retry = false;
                }
                on_delta(delta);
            };
            loop {
                let chunk = match tokio::time::timeout(idle, response.chunk()).await {
                    Err(_) => {
                        interruption = Some(LlmError::Transport("流式响应空闲超时".into()));
                        break;
                    }
                    Ok(result) => match result {
                        Ok(Some(chunk)) => chunk,
                        Ok(None) => break,
                        Err(err) => {
                            interruption = Some(LlmError::Transport(format!(
                                "流式传输中断：{}",
                                transport_detail(err)
                            )));
                            break;
                        }
                    },
                };
                buffer.extend_from_slice(&chunk);
                if let Err(err) = drain_sse(&mut buffer, api, &mut assemblers, &mut forward) {
                    interruption = Some(err);
                    break;
                }
                if assemblers.terminal {
                    buffer.clear();
                    break;
                }
                tokio::task::yield_now().await;
                if buffer.len() > MAX_RESPONSE_BYTES {
                    interruption = Some(frame_too_large());
                    break;
                }
            }
            if interruption.is_none()
                && !buffer.is_empty()
                && let Err(err) = std::str::from_utf8(&buffer)
                    .map_err(|err| LlmError::Decode(err.to_string()))
                    .and_then(|frame| dispatch(frame, api, &mut assemblers, &mut forward))
            {
                interruption = Some(err);
            }
        }
        if interruption.is_none() && !assemblers.terminal {
            interruption = Some(LlmError::Transport("流式响应在完成事件之前结束".into()));
        }
        if let Some(error) = interruption {
            return if !can_retry {
                Attempt::Finished(assemblers.finish(api).failed(error.to_string()))
            } else {
                Attempt::Failed {
                    error,
                    retry: Retry::StreamAfter(Duration::ZERO),
                }
            };
        }
        let completion = assemblers.finish(api);
        if completion.stop_reason == StopReason::Stop
            && completion.text().trim().is_empty()
            && !req
                .model
                .context_window
                .is_some_and(|w| completion.usage.exceeds_window(w))
        {
            return if can_retry {
                Attempt::Failed {
                    error: LlmError::EmptyResponse,
                    retry: Retry::StreamAfter(Duration::ZERO),
                }
            } else {
                Attempt::Finished(completion.failed(LlmError::EmptyResponse.to_string()))
            };
        }
        Attempt::Finished(completion)
    }
}

async fn bounded_body(
    mut response: reqwest::Response,
    idle: Duration,
    limit: usize,
) -> Result<String, LlmError> {
    let mut bytes = Vec::new();
    loop {
        let chunk = tokio::time::timeout(idle, response.chunk())
            .await
            .map_err(|_| LlmError::Transport("读取响应超时".into()))?
            .map_err(|err| LlmError::Transport(transport_detail(err)))?;
        let Some(chunk) = chunk else {
            break;
        };
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(LlmError::Decode("响应超过大小限制".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Append a path to a base URL, unless the user already configured the full one.
///
/// A base URL is written by hand in the config, and people write it both ways — the API root
/// and the endpoint itself — so the suffix is added only when it is missing. Trailing slashes
/// are tolerated for the same reason.
///
/// Shared rather than repeated per dialect: the rule is about how a URL is written down, which
/// has nothing to do with which provider is on the other end.
pub fn endpoint(base_url: &str, path: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with(path) {
        trimmed.to_string()
    } else {
        format!("{trimmed}{path}")
    }
}

/// Decode one SSE payload into a typed frame, or `None` when it carries no JSON.
///
/// The three dialects differ only in which struct they decode into, so the rule about what
/// an unparseable frame means lives here once rather than three times. `[DONE]` is a
/// terminator rather than an error: OpenAI ends its stream with it, the others simply stop.
///
/// The payload is truncated in the error message because a malformed frame is often a whole
/// HTML error page, and the transcript should say what went wrong rather than reproduce it.
pub fn decode_frame<T: serde::de::DeserializeOwned>(payload: &str) -> Result<Option<T>, LlmError> {
    let trimmed = payload.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(None);
    }
    serde_json::from_str(trimmed).map(Some).map_err(|err| {
        LlmError::Decode(format!(
            "{err}: {}",
            crate::util::truncate(trimmed, 300, "…")
        ))
    })
}

fn dispatch(
    frame: &str,
    api: Api,
    assemblers: &mut Assemblers,
    on_delta: &mut dyn FnMut(Delta),
) -> Result<(), LlmError> {
    match parse_sse_frame(frame, api)? {
        Some(Frame::Anthropic(event)) => {
            assemblers.terminal |= matches!(event.kind.as_str(), "message_stop" | "error");
            assemblers.anthropic.feed(*event, on_delta);
        }
        Some(Frame::Responses(event)) => {
            assemblers.terminal |= matches!(
                event.kind.as_str(),
                "response.completed" | "response.incomplete" | "response.failed" | "error"
            );
            event.feed(&mut assemblers.responses, on_delta);
        }
        None => {}
    }
    Ok(())
}

/// Pull the interesting part out of an error body without assuming its shape.
pub fn describe_error(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        let message = value
            .pointer("/error/message")
            .or_else(|| value.pointer("/error/detail"))
            .or_else(|| value.pointer("/message"))
            .or_else(|| value.pointer("/detail"))
            .and_then(|v| v.as_str());
        if let Some(message) = message {
            return message.to_string();
        }
    }
    crate::util::truncate(body.trim(), 600, "…")
}

/// Split one SSE frame into its `event:` name and concatenated `data:` payload.
fn parse_sse_frame(frame: &str, api: Api) -> Result<Option<Frame>, LlmError> {
    let mut event_name: Option<String> = None;
    let mut data = String::new();
    for line in frame.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("event:") {
            event_name = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.trim_start());
        }
    }
    if data.trim().is_empty() || data.trim() == "[DONE]" {
        return Ok(None);
    }
    Ok(match api {
        Api::AnthropicMessages => anthropic::parse_event(event_name.as_deref(), &data)?
            .map(|e| Frame::Anthropic(Box::new(e))),
        Api::OpenAiResponses => {
            responses::parse_frame(&data)?.map(|e| Frame::Responses(Box::new(e)))
        }
    })
}

/// Serialize the same typed body as normal turns, preserving object-field ordering.
#[derive(serde::Serialize)]
#[serde(untagged)]
pub enum SummaryBody {
    Messages(anthropic::MessagesRequest),
    Responses(responses::ResponsesRequest),
}

/// Keep cached schemas while prohibiting tool invocation for the auxiliary request.
///
/// Streams over SSE like normal turns so gateways can flush headers and keep-alives during
/// long-context prefill without hitting client or proxy response-header timeouts.
pub fn summary_request_body(req: &Request<'_>) -> Result<SummaryBody, LlmError> {
    Ok(match api_of(req.provider)? {
        Api::AnthropicMessages => {
            let mut body = anthropic::build_request(req);
            body.stream = true;
            body.prohibit_tools();
            SummaryBody::Messages(body)
        }
        Api::OpenAiResponses => {
            let mut body = responses::build_request(req, true);
            body.prohibit_tools();
            SummaryBody::Responses(body)
        }
    })
}

/// Decode only complete frames, so a transport chunk may split any UTF-8 code point.
fn drain_sse(
    buffer: &mut Vec<u8>,
    api: Api,
    assemblers: &mut Assemblers,
    on_delta: &mut dyn FnMut(Delta),
) -> Result<(), LlmError> {
    let mut consumed = 0;
    loop {
        let rest = &buffer[consumed..];
        let end = rest.iter().enumerate().find_map(|(i, b)| {
            if *b != b'\n' {
                return None;
            }
            if rest.get(i + 1) == Some(&b'\n') {
                return Some(i + 2);
            }
            if rest.get(i + 1..i + 3) == Some(b"\r\n") {
                return Some(i + 3);
            }
            None
        });
        let Some(end) = end else { break };
        if end > MAX_RESPONSE_BYTES {
            return Err(frame_too_large());
        }
        let frame =
            std::str::from_utf8(&rest[..end]).map_err(|err| LlmError::Decode(err.to_string()))?;
        dispatch(frame, api, assemblers, on_delta)?;
        consumed += end;
        if assemblers.terminal {
            buffer.clear();
            return Ok(());
        }
    }
    buffer.drain(..consumed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_prefix(api: Api) -> Vec<serde_json::Value> {
        let args = r#"{"path":"must-not-exist","content":"bad"}"#;
        match api {
            Api::OpenAiResponses => vec![
                serde_json::json!({"type":"response.output_text.delta", "output_index":0, "delta":"已生成的正文"}),
                serde_json::json!({"type":"response.output_item.added", "output_index":1, "item":{"type":"function_call", "id":"fc1", "call_id":"c1", "name":"write", "arguments":args}}),
            ],
            Api::AnthropicMessages => vec![
                serde_json::json!({"type":"content_block_start", "index":0, "content_block":{"type":"text","text":""}}),
                serde_json::json!({"type":"content_block_delta", "index":0, "delta":{"type":"text_delta","text":"已生成的正文"}}),
                serde_json::json!({"type":"content_block_start", "index":1, "content_block":{"type":"tool_use","id":"c1","name":"write","input":{}}}),
                serde_json::json!({"type":"content_block_delta", "index":1, "delta":{"type":"input_json_delta","partial_json":args}}),
                serde_json::json!({"type":"content_block_stop", "index":1}),
            ],
        }
    }

    #[test]
    fn every_protocol_requires_a_terminal_event_before_releasing_tools() {
        for api in [Api::OpenAiResponses, Api::AnthropicMessages] {
            for terminal in [false, true] {
                let mut assemblers = Assemblers::default();
                let mut sink = |_: Delta| {};
                for event in tool_prefix(api) {
                    dispatch(
                        &format!("data: {event}\n\n"),
                        api,
                        &mut assemblers,
                        &mut sink,
                    )
                    .unwrap();
                }
                if terminal {
                    let events = match api {
                        Api::OpenAiResponses => vec![
                            serde_json::json!({"type":"response.completed","response":{"status":"completed"}}),
                        ],
                        Api::AnthropicMessages => vec![
                            serde_json::json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
                            serde_json::json!({"type":"message_stop"}),
                        ],
                    };
                    for event in events {
                        dispatch(
                            &format!("data: {event}\n\n"),
                            api,
                            &mut assemblers,
                            &mut sink,
                        )
                        .unwrap();
                    }
                } else {
                    dispatch("data: [DONE]\n\n", api, &mut assemblers, &mut sink).unwrap();
                }
                let completion = assemblers.finish(api);
                assert_eq!(completion.text(), "已生成的正文");
                assert_eq!(
                    completion.stop_reason,
                    if terminal {
                        super::super::StopReason::ToolUse
                    } else {
                        super::super::StopReason::Error
                    }
                );
                assert_eq!(completion.tool_calls().len(), usize::from(terminal));
            }
        }
    }

    #[test]
    fn in_band_errors_discard_tools_and_preserve_partial_text() {
        for api in [Api::OpenAiResponses, Api::AnthropicMessages] {
            let mut assemblers = Assemblers::default();
            let mut sink = |_: Delta| {};
            for event in tool_prefix(api) {
                dispatch(
                    &format!("data: {event}\n\n"),
                    api,
                    &mut assemblers,
                    &mut sink,
                )
                .unwrap();
            }
            let error = match api {
                Api::OpenAiResponses => {
                    serde_json::json!({"type":"error","message":"upstream failed"})
                }
                Api::AnthropicMessages => {
                    serde_json::json!({"type":"error","error":{"type":"overloaded_error","message":"upstream failed"}})
                }
            };
            dispatch(
                &format!("data: {error}\n\n"),
                api,
                &mut assemblers,
                &mut sink,
            )
            .unwrap();
            let completion = assemblers.finish(api);
            assert_eq!(completion.text(), "已生成的正文");
            assert!(completion.tool_calls().is_empty());
            assert!(
                completion
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("upstream failed")
            );
        }
    }

    #[test]
    fn incomplete_responses_without_a_reason_are_errors() {
        let mut assemblers = Assemblers::default();
        let api = Api::OpenAiResponses;
        let mut sink = |_: Delta| {};
        for event in tool_prefix(api) {
            dispatch(
                &format!("data: {event}\n\n"),
                api,
                &mut assemblers,
                &mut sink,
            )
            .unwrap();
        }
        dispatch(
            r#"data: {"type":"response.incomplete","response":{"status":"incomplete"}}

"#,
            api,
            &mut assemblers,
            &mut sink,
        )
        .unwrap();
        let completion = assemblers.finish(api);
        assert_eq!(completion.stop_reason, super::super::StopReason::Error);
        assert!(completion.tool_calls().is_empty());
        assert!(completion.error.is_some());
    }

    #[test]
    fn utf8_and_crlf_frames_survive_every_transport_boundary() {
        let bytes = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"中文🙂\"}\r\n\r\n"
            .as_bytes();
        for split in 0..=bytes.len() {
            let mut buffer = Vec::new();
            let mut assemblers = Assemblers::default();
            let mut text = String::new();
            let mut sink = |delta| {
                if let Delta::Text(part) = delta {
                    text.push_str(&part);
                }
            };
            for part in [&bytes[..split], &bytes[split..]] {
                buffer.extend_from_slice(part);
                drain_sse(
                    &mut buffer,
                    Api::OpenAiResponses,
                    &mut assemblers,
                    &mut sink,
                )
                .unwrap();
            }
            assert!(buffer.is_empty());
            assert_eq!(text, "中文🙂");
        }
    }

    #[test]
    fn error_bodies_are_unwrapped_from_their_envelope() {
        assert_eq!(
            describe_error(r#"{"error":{"message":"prompt is too long"}}"#),
            "prompt is too long"
        );
        assert_eq!(describe_error(r#"{"message":"bad key"}"#), "bad key");
        assert_eq!(describe_error("plain failure"), "plain failure");
    }

    #[test]
    fn sse_frames_are_split_on_event_and_data_lines() {
        let frame =
            "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"text\":\"hi\"}}\n\n";
        match parse_sse_frame(frame, Api::AnthropicMessages).unwrap() {
            Some(Frame::Anthropic(event)) => assert_eq!(event.kind, "content_block_delta"),
            _ => panic!("expected an anthropic event"),
        }
        // The Responses API names the event twice — once as an SSE `event:` line and once
        // inside the payload — and the payload is the copy that is trusted.
        let frame = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"x\"}\n\n";
        match parse_sse_frame(frame, Api::OpenAiResponses).unwrap() {
            Some(Frame::Responses(event)) => assert_eq!(event.kind, "response.output_text.delta"),
            _ => panic!("expected a responses event"),
        }
        assert!(
            parse_sse_frame("\n", Api::OpenAiResponses)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_provider_with_an_unknown_api_is_reported_rather_than_misread() {
        // The config validates the name at start-up, so this is the guard behind that: a
        // hand-built provider must not silently fall through to another protocol.
        let provider: Provider = serde_json::from_str(
            r#"{"name":"weird","api":"openai-nonsense","base_url":"url","models":[]}"#,
        )
        .unwrap();
        match api_of(&provider) {
            Err(LlmError::UnknownApi(name, api)) => {
                assert_eq!(name, "weird");
                assert_eq!(api, "openai-nonsense");
            }
            other => panic!("expected an unknown-api error, got {other:?}"),
        }
    }

    #[test]
    fn the_backoff_doubles_and_stops_climbing() {
        let base = Duration::from_millis(500);
        // 0.5s, 1s, 2s, 4s, 8s: about fifteen seconds over the whole budget.
        let expected = [500u64, 1000, 2000, 4000, 8000];
        for (index, millis) in expected.iter().enumerate() {
            assert_eq!(
                retry_delay(base, index as u32 + 1),
                Duration::from_millis(*millis)
            );
        }
        // The ceiling holds no matter how far the shift would go.
        assert_eq!(retry_delay(base, 30), RETRY_MAX_DELAY);
    }

    #[test]
    fn rate_limits_are_reported_rather_than_waited_out() {
        // A 429 is not "the server had trouble with this attempt" — it is "this account has
        // spent its allowance". Waiting out an allowance can take minutes, and whether to
        // spend that time is the user's decision, not one to make for them while the session
        // sits there. So it ends the turn, and the request is not lost: pressing Enter sends
        // it again.
        assert!(
            matches!(retry_for_status(429, None), Retry::Never),
            "a rate limit must not be retried"
        );
        assert!(
            matches!(
                retry_for_status(429, Some(Duration::from_secs(10))),
                Retry::Never
            ),
            "not even when the server offers a Retry-After"
        );
        // The 5xx family still means the attempt itself failed.
        for status in [500u16, 502, 503, 504, 529] {
            assert!(
                matches!(retry_for_status(status, None), Retry::After(_)),
                "{status} should be retried"
            );
        }
        // The rest describe the request, and would describe it again.
        for status in [400u16, 401, 403, 404, 422, 499] {
            assert!(
                matches!(retry_for_status(status, None), Retry::Never),
                "{status} should not be retried"
            );
        }
    }

    #[test]
    fn a_retry_after_longer_than_the_backoff_wins_and_is_capped() {
        // The server asked; that beats the schedule. 503 and not 429: a rate limit is no
        // longer retried at all, so `Retry-After` has nothing to lengthen there.
        assert!(matches!(
            retry_for_status(503, Some(Duration::from_secs(10))),
            Retry::After(delay) if delay == Duration::from_secs(10)
        ));
        // But not without limit: an hour is a session parked with a notice on screen.
        assert!(matches!(
            retry_for_status(503, Some(Duration::from_secs(3600))),
            Retry::After(delay) if delay == RETRY_MAX_DELAY
        ));
    }

    #[test]
    fn retry_after_is_read_as_seconds_and_stays_quiet_about_anything_else() {
        assert_eq!(parse_retry_after("3"), Some(Duration::from_secs(3)));
        assert_eq!(parse_retry_after(" 12 "), Some(Duration::from_secs(12)));
        assert_eq!(parse_retry_after("0"), Some(Duration::ZERO));
        // The HTTP-date form is legal and unused: ignoring it falls back to the backoff,
        // which costs a fraction of a second and cannot fail the request.
        assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None);
        assert_eq!(parse_retry_after("later"), None);
        assert_eq!(parse_retry_after(""), None);
    }

    /// Accept one connection and return the request body it carried.
    ///
    /// Both scripted servers below need the same three steps — accept, read the headers,
    /// read the body — and differ only in what they answer with. Returning `None` means the
    /// deadline passed, which is how a server stops waiting for a request the client decided
    /// not to send: that is what makes "the second connection was never attempted" a fact a
    /// test can assert rather than a sleep it hopes is long enough.
    fn accept_request(
        listener: &std::net::TcpListener,
        timeout: std::time::Duration,
    ) -> Option<(std::net::TcpStream, String)> {
        use std::io::{BufRead, Read, Write};
        let deadline = std::time::Instant::now() + timeout;
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(err) => panic!("{err}"),
            }
        };
        // macOS inherits O_NONBLOCK from the listener; reads below use a timeout.
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut reader = std::io::BufReader::new(socket.try_clone().unwrap());
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).unwrap();
        let _ = socket.flush();
        Some((socket, String::from_utf8_lossy(&body).to_string()))
    }

    /// A response with an explicit body and a `Content-Length` that may overstate it.
    ///
    /// Overstating is how a test asks for a broken stream: the client reads what arrived,
    /// then finds the connection closed before the length it was promised.
    fn respond(socket: &mut std::net::TcpStream, status: u16, body: &str, declared_extra: usize) {
        use std::io::Write;
        let reason = if status == 200 { "OK" } else { "Error" };
        let content_type = if status == 200 {
            "text/event-stream"
        } else {
            "application/json"
        };
        write!(
            socket,
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len() + declared_extra
        )
        .unwrap();
        socket.flush().unwrap();
    }

    fn scripted_server(statuses: Vec<u16>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        response_server(statuses.into_iter().map(|status| {
            let body = if status == 200 {
                "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"hello\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n".to_string()
            } else {
                r#"{"error":{"message":"busy"}}"#.to_string()
            };
            (status, body)
        }).collect())
    }

    fn response_server(
        responses: Vec<(u16, String)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (index, (status, response)) in responses.into_iter().enumerate() {
                let Some((mut socket, body)) =
                    accept_request(&listener, std::time::Duration::from_secs(10))
                else {
                    panic!("connection {index} never arrived");
                };
                seen.push(body);
                respond(&mut socket, status, &response, 0);
            }
            seen
        });
        (format!("http://{address}/v1"), handle)
    }

    fn streaming_request<'a>(
        provider: &'a Provider,
        model: &'a crate::config::ModelConfig,
        messages: &'a [super::super::Message],
        tools: &'a [super::super::ToolSpec],
    ) -> Request<'a> {
        Request {
            model,
            provider,
            messages,
            tools,
            level: "high",
            session_id: "test-session",
            cache_hints: false,
        }
    }

    #[tokio::test]
    async fn thinking_only_eof_and_empty_completions_share_the_stream_budget() {
        let thinking =
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"discard\"}\n\n";
        let truncated = format!(
            "{thinking}data: {{\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\""
        );
        let empty = format!(
            "{thinking}data: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\"}}}}\n\n"
        );
        let answer = "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n";
        for limit in [0, 1, 2] {
            let mut replies = vec![
                (200, truncated.clone()),
                (200, empty.clone()),
                (200, answer.into()),
            ];
            replies.truncate(limit + 1);
            let (base_url, server) = response_server(replies);
            let provider = Provider {
                api: "responses".into(),
                base_url,
                api_key: Some("test".into()),
                stream_max_retries: Some(limit as u32),
                request_max_retries: Some(0),
                ..Default::default()
            };
            let model = crate::config::ModelConfig::default();
            let mut retries = Vec::new();
            let result = Client::local_test_client()
                .stream(
                    &streaming_request(&provider, &model, &[], &[]),
                    &mut |delta| {
                        if let Delta::Retry(retry) = delta {
                            retries.push(retry);
                        }
                    },
                )
                .await;
            let requests = server.join().unwrap();
            assert_eq!(requests.len(), limit + 1);
            assert!(requests.iter().all(|r| r == &requests[0]));
            assert_eq!(retries.len(), limit);
            match limit {
                0 => assert!(result.unwrap_err().to_string().contains("EOF")),
                1 => assert!(matches!(result, Err(LlmError::EmptyResponse))),
                _ => {
                    let completion = result.unwrap();
                    assert_eq!(completion.text(), "ok");
                    assert!(completion.message.thinking().is_empty());
                    assert_eq!(retries[0].attempt, 1);
                    assert_eq!(retries[0].kind, "decode");
                    assert!(retries[0].error.contains("EOF"));
                    assert_eq!(retries[1].attempt, 2);
                    assert_eq!(retries[1].kind, "empty_response");
                }
            }
        }
    }

    #[tokio::test]
    async fn explicit_terminal_outcomes_and_hosted_tools_are_not_replayed() {
        for (api, body, expected) in [
            (
                "responses",
                "data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n",
                StopReason::Length,
            ),
            (
                "responses",
                "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"web_search_call\",\"id\":\"s\"}}\n\n",
                StopReason::Error,
            ),
            (
                "responses",
                "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"failed\"}}}\n\n",
                StopReason::Error,
            ),
            (
                "messages",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"pause_turn\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n",
                StopReason::Pause,
            ),
        ] {
            let (base_url, server) = response_server(vec![(200, body.into())]);
            let provider = Provider {
                api: api.into(),
                base_url,
                api_key: Some("test".into()),
                ..Default::default()
            };
            let model = crate::config::ModelConfig::default();
            let mut events = Vec::new();
            let result = Client::local_test_client()
                .stream(&streaming_request(&provider, &model, &[], &[]), &mut |d| {
                    events.push(d)
                })
                .await
                .unwrap();
            server.join().unwrap();
            assert_eq!(result.stop_reason, expected);
            assert!(!events.iter().any(|d| matches!(d, Delta::Retry(_))));
        }
    }

    #[tokio::test]
    async fn silent_overflow_with_empty_text_is_returned_for_compaction_instead_of_retried() {
        let body = "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":1000,\"output_tokens\":0}}}\n\n";
        let (base_url, server) = response_server(vec![(200, body.into())]);
        let provider = Provider {
            api: "responses".into(),
            base_url,
            api_key: Some("test".into()),
            stream_max_retries: Some(2),
            ..Default::default()
        };
        let model = crate::config::ModelConfig {
            id: "m".into(),
            context_window: Some(500),
            ..Default::default()
        };
        let mut retries = Vec::new();
        let completion = Client::local_test_client()
            .stream(
                &streaming_request(&provider, &model, &[], &[]),
                &mut |delta| {
                    if let Delta::Retry(retry) = delta {
                        retries.push(retry);
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(server.join().unwrap().len(), 1);
        assert!(retries.is_empty());
        assert_eq!(completion.stop_reason, StopReason::Stop);
        assert!(completion.usage.exceeds_window(500));
    }

    #[tokio::test]
    async fn terminal_events_finish_without_waiting_for_http_eof() {
        for (api, body, failed) in [
            (
                "responses",
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n",
                false,
            ),
            (
                "responses",
                "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\"}}\n\n",
                true,
            ),
            (
                "messages",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n",
                false,
            ),
            (
                "messages",
                "data: {\"type\":\"error\",\"error\":{\"message\":\"failed\"}}\n\n",
                true,
            ),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = accept_request(&listener, Duration::from_secs(5)).unwrap();
                // A poisoned suffix must also be ignored after the terminal event.
                respond(
                    &mut socket,
                    200,
                    &format!("{body}data: invalid json\n\n"),
                    9999,
                );
                let _ = wait.recv_timeout(Duration::from_secs(5));
            });
            let provider: Provider = serde_json::from_value(serde_json::json!({
                "name":"test", "api":api, "base_url":format!("http://{address}"), "api_key":"k"
            }))
            .unwrap();
            let model = crate::config::ModelConfig {
                id: "m".into(),
                ..Default::default()
            };
            let client = Client::local_test_client();
            let result = tokio::time::timeout(
                Duration::from_secs(1),
                client.stream(&streaming_request(&provider, &model, &[], &[]), &mut |_| {}),
            )
            .await;
            drop(release);
            server.join().unwrap();
            let completion = result.expect("terminal event must end the stream").unwrap();
            if !failed {
                assert_eq!(completion.text(), "ok");
            }
            assert_eq!(
                completion.stop_reason == super::super::StopReason::Error,
                failed
            );
        }
    }

    #[tokio::test]
    async fn idle_timeout_and_stream_retry_budget_are_independent() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = accept_request(&listener, Duration::from_secs(5)).unwrap();
            respond(&mut socket, 200, ": heartbeat\n\n", 999);
            let _ = wait.recv_timeout(Duration::from_secs(5));
        });
        let provider: Provider = serde_json::from_value(serde_json::json!({
            "name":"test", "api":"responses", "base_url":format!("http://{address}"), "api_key":"k",
            "stream_max_retries":0, "request_max_retries":5, "stream_idle_timeout_ms":100
        }))
        .unwrap();
        let model = crate::config::ModelConfig {
            id: "m".into(),
            ..Default::default()
        };
        let mut notices = Vec::new();
        let client = Client::local_test_client();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.stream(
                &streaming_request(&provider, &model, &[], &[]),
                &mut |delta| notices.push(delta),
            ),
        )
        .await;
        drop(release);
        server.join().unwrap();
        assert!(
            result
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("空闲超时")
        );
        assert!(notices.is_empty());
    }

    #[tokio::test]
    async fn a_transient_failure_is_retried_and_the_answer_arrives() {
        // 503, not 429: the retried statuses are the ones that describe a failed *attempt*.
        let (base_url, server) = scripted_server(vec![503, 503, 200]);
        // Local endpoints can use an empty key; redaction must leave diagnostics readable.
        let config: crate::config::Config = serde_json::from_value(serde_json::json!({
            "providers":[{"name":"test","api":"responses","base_url":base_url,"api_key":"",
                "models":[{"id":"m"}]}],
            "default_model":"test/m"
        }))
        .unwrap();
        let (provider, model) = config.find("test/m").unwrap();
        let messages = vec![super::super::Message::user_text("hi")];
        let mut notices = Vec::new();
        let client = Client::local_test_client();
        let completion = client
            .stream(
                &streaming_request(provider, model, &messages, &[]),
                &mut |delta| {
                    if let Delta::Retry(retry) = delta {
                        notices.push(retry);
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(completion.text(), "hello");
        let seen = server.join().unwrap();
        // Three requests, and the two failures said so.
        assert_eq!(seen.len(), 3);
        assert_eq!(notices.len(), 2, "{notices:?}");
        for (index, retry) in notices.iter().enumerate() {
            assert_eq!(retry.attempt as usize, index + 1);
            assert_eq!(retry.limit, 5);
            assert_eq!(retry.kind, "http");
            assert!(retry.error.contains("503"));
            assert!(retry.delay_ms > 0);
        }
    }

    #[tokio::test]
    async fn the_budget_runs_out_after_five_retries() {
        // Six responses for one request: the original and the five retries.
        let (base_url, server) = scripted_server(vec![503, 503, 503, 503, 503, 503]);
        let config: crate::config::Config = serde_json::from_value(serde_json::json!({
            "providers":[{"name":"test","api":"responses","base_url":base_url,"api_key":"k",
                "models":[{"id":"m"}]}],
            "default_model":"test/m"
        }))
        .unwrap();
        let (provider, model) = config.find("test/m").unwrap();
        let messages = vec![super::super::Message::user_text("hi")];
        let client = Client::local_test_client();
        let error = client
            .stream(
                &streaming_request(provider, model, &messages, &[]),
                &mut |_| {},
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, LlmError::Api { status: 503, .. }),
            "{error:?}"
        );
        let seen = server.join().unwrap();
        assert_eq!(seen.len(), DEFAULT_REQUEST_RETRIES as usize + 1);
    }

    #[tokio::test]
    async fn a_request_the_server_rejected_outright_is_not_resent() {
        // 400 is a statement about the request, and the retries would produce it five more
        // times. One connection is all the server should see.
        let (base_url, server) = scripted_server(vec![400]);
        let config: crate::config::Config = serde_json::from_value(serde_json::json!({
            "providers":[{"name":"test","api":"responses","base_url":base_url,"api_key":"k",
                "models":[{"id":"m"}]}],
            "default_model":"test/m"
        }))
        .unwrap();
        let (provider, model) = config.find("test/m").unwrap();
        let messages = vec![super::super::Message::user_text("hi")];
        let client = Client::local_test_client();
        let error = client
            .stream(
                &streaming_request(provider, model, &messages, &[]),
                &mut |_| {},
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, LlmError::Api { status: 400, .. }),
            "{error:?}"
        );
        assert_eq!(server.join().unwrap().len(), 1);
    }

    /// A server that sends part of an SSE body and then drops the connection.
    ///
    /// `Content-Length` promises more than is written, so the client sees a broken stream
    /// rather than a clean end — which is what a dropped connection looks like.
    fn truncated_server(preamble: &'static str) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            // One request is expected. The second `accept` waits briefly rather than
            // blocking forever, so a retry would be *seen* rather than hang the test.
            let Some((mut socket, body)) =
                accept_request(&listener, std::time::Duration::from_secs(5))
            else {
                return seen;
            };
            seen.push(body);
            respond(&mut socket, 200, &format!("data: {preamble}\n\n"), 500);
            drop(socket);
            if accept_request(&listener, std::time::Duration::from_secs(2)).is_some() {
                panic!("the stream was retried after delivering text");
            }
            seen
        });
        (format!("http://{address}/v1"), handle)
    }

    #[tokio::test]
    async fn a_stream_that_broke_after_delivering_text_is_never_sent_again() {
        // The half-answer is real output the user can read, and the caller records it as the
        // assistant's message. A retry would print a second copy of it.
        let preamble =
            r#"{"type":"response.output_text.delta","output_index":0,"delta":"已经写出来的正文"}"#;
        let (base_url, server) = truncated_server(preamble);
        let config: crate::config::Config = serde_json::from_value(serde_json::json!({
            "providers":[{"name":"test","api":"responses","base_url":base_url,"api_key":"k",
                "models":[{"id":"m"}]}],
            "default_model":"test/m"
        }))
        .unwrap();
        let (provider, model) = config.find("test/m").unwrap();
        let messages = vec![super::super::Message::user_text("hi")];
        let mut text = String::new();
        let client = Client::local_test_client();
        let completion = client
            .stream(
                &streaming_request(provider, model, &messages, &[]),
                &mut |delta| {
                    if let Delta::Text(chunk) = delta {
                        text.push_str(&chunk);
                    }
                },
            )
            .await
            .unwrap();
        // Whatever arrived is kept, and the completion says the stream did not finish.
        assert_eq!(text, "已经写出来的正文");
        assert_eq!(completion.text(), "已经写出来的正文");
        assert!(completion.error.is_some(), "{completion:?}");
        assert_eq!(completion.stop_reason, super::super::StopReason::Error);
        // One connection: the answer was on screen, so there was nothing to retry.
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn complete_streams_summary_and_survives_keepalives_past_idle_timeout() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, raw) = accept_request(&listener, Duration::from_secs(5)).unwrap();
            socket.set_nodelay(true).unwrap();
            let req: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(req["stream"], true);
            assert_eq!(req["tool_choice"], "none");
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            socket.flush().unwrap();
            // Total wait (600ms) exceeds stream_idle_timeout_ms (400ms), kept alive by comments.
            for _ in 0..6 {
                socket.write_all(b": keep-alive\n\n").unwrap();
                socket.flush().unwrap();
                std::thread::sleep(Duration::from_millis(100));
            }
            socket
                .write_all(
                    b"data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"## Goal\\nok\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
                )
                .unwrap();
            socket.flush().unwrap();
        });
        let provider: Provider = serde_json::from_value(serde_json::json!({
            "name":"test", "api":"responses", "base_url":format!("http://{address}/v1"), "api_key":"k",
            "stream_idle_timeout_ms":400, "request_max_retries":0, "stream_max_retries":0
        }))
        .unwrap();
        let model = crate::config::ModelConfig {
            id: "m".into(),
            ..Default::default()
        };
        let messages = vec![super::super::Message::user_text("summarize")];
        let tools = vec![super::super::ToolSpec {
            name: "read".into(),
            description: "read file".into(),
            parameters: serde_json::json!({"type":"object"}),
        }];
        let completion = Client::local_test_client()
            .complete(&streaming_request(&provider, &model, &messages, &tools))
            .await
            .unwrap();
        server.join().unwrap();
        assert_eq!(completion.text(), "## Goal\nok");
        assert_eq!(completion.stop_reason, StopReason::Stop);
    }

    #[tokio::test]
    async fn complete_retries_midstream_drop_because_nothing_was_rendered() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            // Attempt 1: partial summary text followed by an abrupt EOF.
            let (mut s1, body1) = accept_request(&listener, Duration::from_secs(5)).unwrap();
            seen.push(body1);
            respond(
                &mut s1,
                200,
                "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"half\"}\n\n",
                500,
            );
            drop(s1);
            // Attempt 2: full summary succeeds cleanly.
            let (mut s2, body2) = accept_request(&listener, Duration::from_secs(5)).unwrap();
            seen.push(body2);
            respond(
                &mut s2,
                200,
                "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"## Goal\\ncomplete\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
                0,
            );
            seen
        });
        let provider: Provider = serde_json::from_value(serde_json::json!({
            "name":"test", "api":"responses", "base_url":format!("http://{address}/v1"), "api_key":"k",
            "stream_max_retries":1, "request_max_retries":0
        }))
        .unwrap();
        let model = crate::config::ModelConfig {
            id: "m".into(),
            ..Default::default()
        };
        let messages = vec![super::super::Message::user_text("summarize")];
        let completion = Client::local_test_client()
            .complete(&streaming_request(&provider, &model, &messages, &[]))
            .await
            .unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
        assert_eq!(completion.text(), "## Goal\ncomplete");
        assert_eq!(completion.stop_reason, StopReason::Stop);
    }
}
