//! OpenAI Responses API (`/v1/responses`), including the Codex-style gateways in front of it.
//!
//! The shape differs from Chat Completions in three ways that matter here:
//!
//! * The system prompt is a top-level `instructions` string, not a message.
//! * The conversation is a flat `input` list of items — a tool result is its own
//!   `function_call_output` item rather than a message with a role — so one historical
//!   message can expand to several items.
//! * A stateless request replays reasoning in the format the server returned, either
//!   plain reasoning content or a summary with an optional encrypted payload.
//!
//! Struct field order keeps the request prefix stable between turns for prompt caching.

use serde::{Deserialize, Serialize};

use super::compat::Compat;
use super::{Block, Completion, Delta, LlmError, Message, Request, StopReason, plan_thinking};
use crate::config::Usage;

/// The Responses API rejects `max_output_tokens` below 16.
const MIN_OUTPUT_TOKENS: u64 = 16;

/// One part of a user message body.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
enum ContentPart {
    Text {
        #[serde(rename = "type")]
        kind: &'static str,
        text: String,
    },
    Image {
        #[serde(rename = "type")]
        kind: &'static str,
        image_url: String,
    },
}

impl ContentPart {
    fn text(text: impl Into<String>) -> Self {
        ContentPart::Text {
            kind: "input_text",
            text: text.into(),
        }
    }

    fn image(media_type: &str, data: &str) -> Self {
        // The same inline data URI the Chat Completions path uses; there is no separate
        // upload endpoint, and one would need somewhere to keep the blob.
        ContentPart::Image {
            kind: "input_image",
            image_url: format!("data:{media_type};base64,{data}"),
        }
    }
}

/// One entry of the flat `input` list. A hosted-search item is replayed as the raw
/// object the server sent; everything else is the struct below. Untagged so a normal
/// item keeps the field order the cache prefix depends on.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
enum InputEntry {
    Raw(serde_json::Map<String, serde_json::Value>),
    Item(InputItem),
}

/// `role` is absent on the item kinds that carry their own `type`, so the field is only
/// serialised where it applies.
#[derive(Debug, Clone, Serialize)]
struct InputItem {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<Vec<ContentPart>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    arguments: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<Box<OutputBody>>,
    /// A replayed reasoning item: the summary is the text the UI showed, and the encrypted
    /// payload is what lets the server pick the thought back up.
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<Vec<SummaryPart>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encrypted_content: Option<String>,
}

/// What a `function_call_output` carries: plain text, or text plus images.
///
/// The API takes either a string or an array of content items for this field. A tool that
/// reads a picture has to hand over the pixels, and a string cannot hold them, so those
/// results go out as the array form. Everything else stays a plain string: it is the shape
/// every tool returned before images existed, and it is the smaller payload.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
enum OutputBody {
    Text(String),
    Items(Vec<ContentPart>),
}

impl OutputBody {
    /// Text alone stays a string; anything with an image becomes the item array.
    fn from(message: &Message) -> Self {
        let Message::Tool { images, .. } = message else {
            return OutputBody::Text(message.text());
        };
        if images.is_empty() {
            return OutputBody::Text(message.text());
        }
        let mut parts = vec![ContentPart::text(message.text())];
        for block in images {
            if let Block::Image { media_type, data } = block {
                parts.push(ContentPart::image(media_type, data));
            }
        }
        OutputBody::Items(parts)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SummaryPart {
    #[serde(rename = "type")]
    kind: String,
    text: String,
}

impl InputItem {
    fn message(role: &'static str, content: Vec<ContentPart>) -> Self {
        InputItem {
            kind: None,
            role: Some(role),
            content: Some(content),
            ..InputItem::empty()
        }
    }

    fn empty() -> Self {
        InputItem {
            kind: None,
            role: None,
            content: None,
            id: None,
            call_id: None,
            name: None,
            arguments: None,
            output: None,
            summary: None,
            encrypted_content: None,
        }
    }
}

/// A function tool, or a hosted search tool that has no name or schema. Untagged so a
/// function tool serialises exactly as it did before search was added.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
enum ToolDef {
    Hosted {
        #[serde(rename = "type")]
        kind: &'static str,
    },
    Function {
        #[serde(rename = "type")]
        kind: &'static str,
        name: String,
        description: String,
        parameters: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
    },
}

#[derive(Debug, Clone, Serialize)]
struct Reasoning {
    effort: String,
    /// `auto` asks for a summary, which is the only reasoning text this API surfaces by
    /// default — the raw chain of thought is never returned.
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct ResponsesRequest {
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    input: Vec<InputEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ToolDef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<Reasoning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    /// Keeps the request stateless, which is what makes the session file the only copy of
    /// the conversation — there is no server-side thread to lose or to leak.
    store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
    /// Without this the reasoning item comes back without its encrypted payload, and a
    /// stateless client cannot replay what it was never given.
    #[serde(skip_serializing_if = "Option::is_none")]
    include: Option<Vec<&'static str>>,
    stream: bool,
}

impl ResponsesRequest {
    pub(crate) fn prohibit_tools(&mut self) {
        if !self.tools.is_empty() {
            self.tool_choice = Some("none");
        }
    }
}

/// Build the request body for one turn.
pub fn build_request(req: &Request<'_>, stream: bool) -> ResponsesRequest {
    let model = req.model;
    let provider = req.provider;
    let compat: Compat = provider.compat(model);
    let max_tokens = model.max_tokens();
    let plan = plan_thinking(model, req.level, max_tokens);
    let sampling = model.sampling_params(plan.effort.as_deref().unwrap_or("off"));

    let mut instructions = None;
    let mut input: Vec<InputEntry> = Vec::new();
    for message in req.messages {
        match message {
            Message::System { content } => instructions = Some(content.clone()),
            Message::User { content: blocks } => {
                let parts: Vec<ContentPart> = blocks
                    .iter()
                    .filter_map(|block| match block {
                        Block::Text { text } => Some(ContentPart::text(text.clone())),
                        Block::Image { media_type, data } => {
                            Some(ContentPart::image(media_type, data))
                        }
                        _ => None,
                    })
                    .collect();
                if !parts.is_empty() {
                    input.push(InputEntry::Item(InputItem::message("user", parts)));
                }
            }
            Message::Assistant {
                content: blocks, ..
            } => {
                // Text, thinking and tool calls are three different item kinds, and their
                // order within the message is the order they were produced in.
                for block in blocks {
                    match block {
                        Block::Thinking {
                            thinking,
                            signature,
                        } => {
                            if let Some(item) =
                                reasoning_item(thinking, signature.as_deref(), provider, model)
                            {
                                input.push(InputEntry::Item(item));
                            }
                        }
                        Block::Text { text } => {
                            // An assistant message is an item of its own, and its part is
                            // an `output_text` rather than the `input_text` a user turn uses.
                            input.push(InputEntry::Item(InputItem::message(
                                "assistant",
                                vec![ContentPart::Text {
                                    kind: "output_text",
                                    text: text.clone(),
                                }],
                            )));
                        }
                        Block::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            input.push(InputEntry::Item(InputItem {
                                kind: Some("function_call"),
                                call_id: Some(id.clone()),
                                name: Some(name.clone()),
                                arguments: Some(arguments.to_string()),
                                ..InputItem::empty()
                            }));
                        }
                        // Same rule as an encrypted reasoning item: only the provider and
                        // model that issued the search item can be sent it back.
                        Block::Hosted {
                            provider: origin,
                            model: origin_model,
                            payload,
                        } => {
                            if origin == &provider.base_url
                                && origin_model == &model.id
                                && let Some(object) = payload.as_object()
                            {
                                input.push(InputEntry::Raw(object.clone()));
                            }
                        }
                        // Citations are for the transcript. The server already folded them
                        // into the answer it produced.
                        Block::Citation { .. }
                        | Block::Image { .. }
                        | Block::RedactedThinking { .. } => {}
                    }
                }
            }
            Message::Tool { tool_call_id, .. } => {
                input.push(InputEntry::Item(InputItem {
                    kind: Some("function_call_output"),
                    call_id: Some(tool_call_id.clone()),
                    output: Some(Box::new(OutputBody::from(message))),
                    ..InputItem::empty()
                }));
            }
        }
        if let Some(notice) = message.output_limit_notice() {
            input.push(InputEntry::Item(InputItem::message(
                "assistant",
                vec![ContentPart::Text {
                    kind: "output_text",
                    text: notice.into(),
                }],
            )));
        }
    }

    let mut tools: Vec<ToolDef> = req
        .tools
        .iter()
        .map(|tool| ToolDef::Function {
            kind: "function",
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters: tool.parameters.clone(),
            strict: compat.supports_strict_mode.then_some(true),
        })
        .collect();
    // After the function tools, so their bytes stay the cache prefix.
    if model.search {
        tools.push(ToolDef::Hosted { kind: "web_search" });
    }

    let reasoning = if compat.deepseek_responses {
        // DeepSeek defaults to high effort when the field is absent.
        Some(Reasoning {
            effort: plan.effort.unwrap_or_else(|| "none".into()),
            summary: None,
        })
    } else {
        plan.effort.map(|effort| Reasoning {
            effort,
            summary: Some("auto"),
        })
    };

    ResponsesRequest {
        model: model.id.clone(),
        instructions,
        input,
        tools,
        tool_choice: (!req.tools.is_empty() || model.search).then_some("auto"),
        max_output_tokens: Some(max_tokens.max(MIN_OUTPUT_TOKENS)),
        reasoning,
        temperature: sampling.and_then(|params| params.temperature),
        top_p: sampling.and_then(|params| params.top_p),
        store: false,
        prompt_cache_key: (req.cache_hints && !compat.deepseek_responses)
            .then(|| req.session_id.to_string()),
        include: (model.reasoning && !compat.deepseek_responses)
            .then(|| vec!["reasoning.encrypted_content"]),
        stream,
    }
}

/// Rebuild the item a stored thinking block came from.
///
/// The signature is the item exactly as the server sent it, which is the only shape the
/// server accepts back. Only signed blocks from the same provider and model are replayed;
/// an unsigned preview or a foreign encrypted payload is not valid input.
fn reasoning_item(
    thinking: &str,
    signature: Option<&str>,
    provider: &crate::config::Provider,
    model: &crate::config::ModelConfig,
) -> Option<InputItem> {
    let stored = decode_signature(signature?)?;
    if stored.provider != provider.base_url || stored.model != model.id {
        return None;
    }
    let mut item = InputItem {
        kind: Some("reasoning"),
        id: stored.id,
        encrypted_content: stored.encrypted_content,
        ..InputItem::empty()
    };
    match stored.format {
        ReasoningFormat::Content => {
            item.content = Some(if thinking.is_empty() {
                Vec::new()
            } else {
                vec![ContentPart::Text {
                    kind: "reasoning_text",
                    text: thinking.to_string(),
                }]
            });
        }
        ReasoningFormat::Summary => {
            item.summary = Some(if thinking.is_empty() {
                Vec::new()
            } else {
                vec![SummaryPart {
                    kind: "summary_text".into(),
                    text: thinking.to_string(),
                }]
            });
        }
    }
    Some(item)
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReasoningFormat {
    #[default]
    Summary,
    Content,
}

/// What a thinking block carries in its `signature` field for this provider.
///
/// The signature is an envelope rather than the raw item because the encrypted payload is
/// only valid for the provider and model that produced it: `/model` can switch mid-session,
/// and replaying foreign encrypted content is an error the user cannot act on. Recording
/// where it came from is what lets a replay be skipped instead.
///
/// The `pi-responses:` prefix also marks the signature as ours, so the other protocols can
/// tell at a glance that it is not theirs to send (see `anthropic`).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredReasoning {
    format: ReasoningFormat,
    /// The provider (`base_url` is what decides where encrypted content can be read back).
    #[serde(default)]
    provider: String,
    /// The model id the payload was issued for.
    #[serde(default)]
    model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encrypted_content: Option<String>,
}

/// Marks a signature as belonging to this provider.
pub const SIGNATURE_PREFIX: &str = "pi-responses:";

/// The signature written into a thinking block.
fn encode_signature(stored: &StoredReasoning) -> Option<String> {
    serde_json::to_string(stored)
        .ok()
        .map(|json| format!("{SIGNATURE_PREFIX}{json}"))
}

/// Read a stored signature back, and only if it is one of ours.
fn decode_signature(signature: &str) -> Option<StoredReasoning> {
    serde_json::from_str(signature.strip_prefix(SIGNATURE_PREFIX)?).ok()
}

/// `base_url` may already name the endpoint; otherwise `/responses` is appended.
pub fn endpoint(base_url: &str) -> String {
    crate::llm::client::endpoint(base_url, "/responses")
}

// ---------------------------------------------------------------------------
// Streaming
// ---------------------------------------------------------------------------

/// One SSE event. Only the fields the assembler needs are kept: the API sends a great deal
/// of bookkeeping (sequence numbers, status objects, the echo of the request) that the
/// agent has no use for.
#[derive(Debug, Deserialize)]
pub struct StreamEvent {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    item: Option<Item>,
    #[serde(default)]
    delta: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
    #[serde(default)]
    output_index: Option<usize>,
    #[serde(default)]
    response: Option<FullResponse>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Item {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary: Option<Vec<SummaryPart>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encrypted_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<Vec<ItemContent>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    arguments: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    action: Option<serde_json::Value>,
    /// Fields this client does not interpret, kept so a search item can be sent back whole.
    #[serde(flatten, default)]
    rest: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ItemContent {
    /// `output_text` or `refusal`. A refusal has no `text`, so the type is what says which
    /// of the two fields to read.
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    refusal: Option<String>,
    #[serde(default)]
    annotations: Vec<Annotation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Annotation {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

impl Annotation {
    fn cite(&self) -> Option<(String, String)> {
        if self.kind != "url_citation" && self.kind != "url" {
            // xAI and OpenAI both use url_citation. Anything with a url is still a citation.
            self.url.as_ref()?;
        }
        let url = self.url.clone().filter(|url| !url.is_empty())?;
        Some((url, self.title.clone().unwrap_or_default()))
    }
}

impl ItemContent {
    fn body(&self) -> Option<&str> {
        if self.kind == "refusal" {
            self.refusal.as_deref().or(self.text.as_deref())
        } else {
            self.text.as_deref().or(self.refusal.as_deref())
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct FullResponse {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    incomplete_details: Option<IncompleteDetails>,
    #[serde(default)]
    error: Option<ProviderError>,
    #[serde(default)]
    usage: Option<WireUsage>,
    #[serde(default)]
    output: Vec<Item>,
}

#[derive(Debug, Clone, Deserialize)]
struct IncompleteDetails {
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ProviderError {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

impl ProviderError {
    fn describe(&self) -> String {
        match (&self.code, &self.message) {
            (Some(code), Some(message)) => format!("{code}: {message}"),
            (None, Some(message)) => message.clone(),
            (Some(code), None) => code.clone(),
            (None, None) => "上游未给出原因".into(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
struct WireUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    input_tokens_details: Option<InputDetails>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct InputDetails {
    #[serde(default)]
    cached_tokens: u64,
}

/// Accumulator shared by the streaming and non-streaming paths.
///
/// Text and thinking are keyed by `output_index` because the API may interleave items; in
/// practice one item is emitted at a time, and the slots keep that assumption from being
/// load-bearing.
#[derive(Debug, Default)]
pub struct Assembler {
    items: Vec<Slot>,
    usage: Usage,
    stop_reason: Option<String>,
    incomplete: Option<String>,
    error: Option<String>,
    saw_terminal: bool,
    search_notice: crate::llm::SearchNotice,
    /// Where the reasoning payloads were issued. Recorded so a signature can be checked
    /// against the provider and model replaying it.
    provider: String,
    model: String,
}

#[derive(Debug, Default)]
struct Slot {
    kind: Option<String>,
    id: Option<String>,
    /// Text of a message item, or the accumulated summary of a reasoning item.
    text: String,
    reasoning_format: ReasoningFormat,
    /// Streaming tool-call arguments, before they parse.
    arguments: String,
    call_id: Option<String>,
    name: Option<String>,
    encrypted_content: Option<String>,
    status: Option<String>,
    action: Option<serde_json::Value>,
    citations: Vec<(String, String)>,
    /// The search item as the server sent it, so the next turn can hand it back unchanged.
    raw: Option<serde_json::Value>,
    index: usize,
}

impl Slot {
    fn matches_item(&self, item: &Item) -> bool {
        self.kind
            .as_ref()
            .zip(item.kind.as_ref())
            .is_none_or(|(a, b)| a == b)
            && self
                .id
                .as_ref()
                .zip(item.id.as_ref())
                .is_none_or(|(a, b)| a == b)
            && self
                .call_id
                .as_ref()
                .zip(item.call_id.as_ref())
                .is_none_or(|(a, b)| a == b)
    }

    /// Completed items can supply text that was not sent as deltas.
    fn complete_text(&mut self, text: String, on_delta: &mut dyn FnMut(Delta)) {
        if let Some(missing) = text.strip_prefix(&self.text)
            && !missing.is_empty()
        {
            match self.kind.as_deref() {
                Some("reasoning") => on_delta(Delta::Thinking(missing.into())),
                Some("message") => on_delta(Delta::Text(missing.into())),
                _ => {}
            }
        }
        self.text = text;
    }
}

impl Assembler {
    /// Tell the assembler where the reasoning it is about to receive comes from, so the
    /// signatures it writes can be checked before being sent back.
    pub fn issued_by(&mut self, provider: &str, model: &str) {
        self.provider = provider.to_string();
        self.model = model.to_string();
    }

    fn slot(&mut self, index: usize) -> &mut Slot {
        while self.items.len() <= index {
            let next = self.items.len();
            self.items.push(Slot {
                index: next,
                ..Slot::default()
            });
        }
        &mut self.items[index]
    }

    fn apply(&mut self, event: StreamEvent, on_delta: &mut dyn FnMut(Delta)) {
        match event.kind.as_str() {
            "response.output_item.added" | "response.output_item.done" => {
                if let Some(item) = event.item {
                    let index = event.output_index.unwrap_or(self.items.len());
                    self.merge_item(index, item, on_delta);
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                if let Some(delta) = event.delta
                    && !delta.is_empty()
                {
                    let index = event.output_index.unwrap_or(0);
                    let slot = self.slot(index);
                    slot.kind.get_or_insert_with(|| "message".into());
                    slot.text.push_str(&delta);
                    on_delta(Delta::Text(delta));
                }
            }
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                if let Some(delta) = event.delta
                    && !delta.is_empty()
                {
                    let index = event.output_index.unwrap_or(0);
                    let slot = self.slot(index);
                    slot.kind.get_or_insert_with(|| "reasoning".into());
                    if event.kind == "response.reasoning_text.delta" {
                        slot.reasoning_format = ReasoningFormat::Content;
                    }
                    slot.text.push_str(&delta);
                    on_delta(Delta::Thinking(delta));
                }
            }
            // A reasoning item is a run of summary parts that have to stay separated, or
            // the paragraphs run together into one sentence.
            "response.reasoning_summary_part.done" => {
                if let Some(index) = event.output_index {
                    let slot = self.slot(index);
                    if !slot.text.is_empty() {
                        slot.text.push_str("\n\n");
                        on_delta(Delta::Thinking("\n\n".into()));
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = event.delta
                    && !delta.is_empty()
                {
                    let index = event.output_index.unwrap_or(0);
                    self.slot(index).arguments.push_str(&delta);
                }
            }
            "response.function_call_arguments.done" => {
                if let Some(index) = event.output_index
                    && let Some(arguments) = event.arguments
                {
                    // The done event carries the final string; a gateway that streamed
                    // nothing would otherwise leave an empty call.
                    let slot = self.slot(index);
                    if arguments.len() >= slot.arguments.len() {
                        slot.arguments = arguments;
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                self.saw_terminal = true;
                self.stop_reason = Some(
                    if event.kind == "response.completed" {
                        "completed"
                    } else {
                        "incomplete"
                    }
                    .into(),
                );
                if let Some(body) = event.response {
                    self.finish_body(body, on_delta);
                }
            }
            "response.failed" => {
                self.saw_terminal = true;
                let body = event.response;
                if let Some(usage) = body.as_ref().and_then(|body| body.usage.as_ref()) {
                    self.set_usage(usage);
                }
                let message = body
                    .as_ref()
                    .and_then(|body| body.error.as_ref())
                    .map(ProviderError::describe)
                    .or_else(|| {
                        body.as_ref()
                            .and_then(|body| body.incomplete_details.as_ref())
                            .and_then(|details| details.reason.clone())
                    })
                    .unwrap_or_else(|| "上游未给出原因".into());
                self.error = Some(message);
            }
            "error" => {
                self.saw_terminal = true;
                self.error = Some(
                    ProviderError {
                        code: event.code,
                        message: event.message,
                    }
                    .describe(),
                );
            }
            _ => {}
        }
    }

    fn merge_item(&mut self, index: usize, item: Item, on_delta: &mut dyn FnMut(Delta)) {
        let search = item
            .kind
            .as_deref()
            .or_else(|| self.items.get(index).and_then(|slot| slot.kind.as_deref()))
            .is_some_and(is_search_call);
        let raw = search.then(|| serde_json::to_value(&item).ok()).flatten();
        let slot = self.slot(index);
        slot.kind = item.kind.or(slot.kind.take());
        slot.id = item.id.or(slot.id.take());
        slot.call_id = item.call_id.or(slot.call_id.take());
        slot.name = item.name.or(slot.name.take());
        if let Some(arguments) = item.arguments.filter(|args| !args.is_empty()) {
            slot.arguments = arguments;
        }
        slot.encrypted_content = item.encrypted_content.or(slot.encrypted_content.take());
        slot.status = item.status.or(slot.status.take());
        slot.action = item.action.or(slot.action.take());
        if search {
            if let Some(raw) = raw {
                slot.raw = Some(raw);
            }
            self.note_search(on_delta);
            return;
        }

        let parts = item.content.unwrap_or_default();
        let citations: Vec<_> = parts
            .iter()
            .flat_map(|p| p.annotations.iter().filter_map(Annotation::cite))
            .collect();
        if !citations.is_empty() {
            slot.citations = citations;
        }
        let mut text: String = parts.iter().filter_map(ItemContent::body).collect();
        if slot.kind.as_deref() == Some("reasoning") {
            if parts.iter().any(|p| p.kind == "reasoning_text") {
                slot.reasoning_format = ReasoningFormat::Content;
            } else if !matches!(slot.reasoning_format, ReasoningFormat::Content)
                && let Some(summary) = item.summary
            {
                text = summary
                    .iter()
                    .map(|part| part.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n\n");
            }
        }
        if !text.is_empty() {
            slot.complete_text(text, on_delta);
        }
    }

    fn finish_body(&mut self, body: FullResponse, on_delta: &mut dyn FnMut(Delta)) {
        if let Some(usage) = &body.usage {
            self.set_usage(usage);
        }
        if let Some(error) = body.error {
            self.error = Some(error.describe());
        }
        // Some gateways omit earlier items from the final array. Match against the
        // pre-final slots once each: prefer stable IDs, then same position, then an
        // anonymous streamed slot of the same kind; never collide with newly appended items.
        let streamed = self.items.len();
        let mut matched = vec![false; streamed];
        for (position, item) in body.output.into_iter().enumerate() {
            let index = (0..streamed)
                .find(|&i| {
                    !matched[i]
                        && (item.id.is_some() && item.id == self.items[i].id
                            || item.call_id.is_some() && item.call_id == self.items[i].call_id)
                        && self.items[i].matches_item(&item)
                })
                .or_else(|| {
                    (position < streamed
                        && !matched[position]
                        && self.items[position].matches_item(&item))
                    .then_some(position)
                })
                .or_else(|| {
                    (0..streamed).find(|&i| {
                        !matched[i]
                            && self.items[i].kind.is_some()
                            && self.items[i].id.is_none()
                            && self.items[i].call_id.is_none()
                            && self.items[i].matches_item(&item)
                    })
                })
                .unwrap_or(self.items.len());
            if index < streamed {
                matched[index] = true;
            }
            self.merge_item(index, item, on_delta);
        }
        self.stop_reason = Some(body.status.unwrap_or_else(|| {
            self.stop_reason
                .clone()
                .unwrap_or_else(|| "completed".into())
        }));
        if let Some(details) = body.incomplete_details
            && let Some(reason) = details.reason
        {
            self.incomplete = Some(reason);
        }
    }

    fn set_usage(&mut self, usage: &WireUsage) {
        let cached = usage
            .input_tokens_details
            .as_ref()
            .map(|details| details.cached_tokens)
            .unwrap_or(0);
        // The API counts cached tokens inside `input_tokens`, so the uncached part is what
        // the footer's hit rate has to be computed from.
        self.usage = Usage {
            input: usage.input_tokens.saturating_sub(cached),
            output: usage.output_tokens,
            cache_read: cached,
            cache_write: 0,
        };
    }

    pub fn finish(mut self) -> Completion {
        let mut content: Vec<Block> = Vec::new();
        self.items.sort_by_key(|slot| slot.index);
        for slot in std::mem::take(&mut self.items) {
            let kind = slot.kind.as_deref().unwrap_or_default();
            match kind {
                kind if is_search_call(kind) => {
                    let payload = slot
                        .raw
                        .clone()
                        .unwrap_or_else(|| search_payload(&slot, kind));
                    content.push(Block::Hosted {
                        provider: self.provider.clone(),
                        model: self.model.clone(),
                        payload,
                    });
                }
                "reasoning" => {
                    if slot.text.trim().is_empty() && slot.encrypted_content.is_none() {
                        continue;
                    }
                    // The signature is the item itself, in the shape the server will accept
                    // back, plus where it came from; see `reasoning_item`.
                    let stored = StoredReasoning {
                        format: slot.reasoning_format,
                        provider: self.provider.clone(),
                        model: self.model.clone(),
                        id: slot.id,
                        encrypted_content: slot.encrypted_content,
                    };
                    content.push(Block::Thinking {
                        thinking: slot.text,
                        signature: encode_signature(&stored),
                    });
                }
                "function_call" => {
                    let Some(name) = slot.name.filter(|name| !name.is_empty()) else {
                        continue;
                    };
                    let arguments = parse_arguments(&slot.arguments);
                    content.push(Block::ToolCall {
                        id: slot
                            .call_id
                            .filter(|id| !id.is_empty())
                            .unwrap_or_else(|| format!("call_{}", slot.index)),
                        name,
                        arguments,
                    });
                }
                _ => {
                    if !slot.text.is_empty() {
                        content.push(Block::Text { text: slot.text });
                    }
                    for (url, title) in slot.citations {
                        content.push(Block::Citation { url, title });
                    }
                }
            }
        }
        let stop_reason = match self.error {
            Some(message) => {
                return Completion {
                    message: Message::Assistant {
                        content,
                        stop_reason: Some(StopReason::Error),
                    },
                    usage: self.usage,
                    stop_reason: StopReason::Error,
                    error: Some(message),
                };
            }
            None => match self.incomplete.as_deref() {
                Some("max_output_tokens") => StopReason::Length,
                Some(_) => StopReason::Error,
                None if self
                    .stop_reason
                    .as_deref()
                    .is_some_and(|status| status != "completed") =>
                {
                    StopReason::Error
                }
                None => {
                    if content
                        .iter()
                        .any(|block| matches!(block, Block::ToolCall { .. }))
                    {
                        StopReason::ToolUse
                    } else {
                        StopReason::Stop
                    }
                }
            },
        };
        Completion {
            message: Message::Assistant {
                content,
                stop_reason: Some(stop_reason),
            },
            usage: self.usage,
            stop_reason,
            error: None,
        }
    }

    pub fn finish_stream(self) -> Completion {
        let confirmed = self.saw_terminal;
        let missing_call = self.items.iter().any(|slot| {
            slot.kind.as_deref() == Some("function_call")
                && (slot.call_id.as_deref().is_none_or(str::is_empty)
                    || slot.name.as_deref().is_none_or(str::is_empty)
                    || slot
                        .status
                        .as_deref()
                        .is_some_and(|status| status != "completed"))
        });
        let incomplete = self.incomplete.clone().or_else(|| {
            self.stop_reason
                .clone()
                .filter(|status| status != "completed")
        });
        let completion = self.finish();
        if completion.error.is_some() {
            return completion.checked();
        }
        if !confirmed {
            return completion.failed("流式响应未收到 response.completed 或其他终止事件");
        }
        if completion.stop_reason == StopReason::Error {
            return completion.failed(format!(
                "响应未完成：{}",
                incomplete.as_deref().unwrap_or("上游未给出原因")
            ));
        }
        if missing_call && completion.stop_reason != StopReason::Length {
            return completion.failed("流式工具调用未完成或缺少 call_id 或名称");
        }
        completion.checked()
    }
}

fn parse_arguments(raw: &str) -> serde_json::Value {
    if raw.trim().is_empty() {
        return serde_json::Value::Object(serde_json::Map::new());
    }
    serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.to_string()))
}

fn is_search_call(kind: &str) -> bool {
    kind == "web_search_call"
}

fn search_payload(slot: &Slot, kind: &str) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert("type".into(), kind.into());
    if let Some(id) = &slot.id {
        map.insert("id".into(), id.clone().into());
    }
    if let Some(status) = &slot.status {
        map.insert("status".into(), status.clone().into());
    }
    if let Some(action) = &slot.action {
        map.insert("action".into(), action.clone());
    }
    serde_json::Value::Object(map)
}

impl Assembler {
    fn note_search(&mut self, on_delta: &mut dyn FnMut(Delta)) {
        self.search_notice.announce(on_delta);
    }
}

/// Parse one SSE payload; `None` for frames that carry no JSON (e.g. `[DONE]`).
pub fn parse_frame(payload: &str) -> Result<Option<StreamEvent>, LlmError> {
    crate::llm::client::decode_frame(payload)
}

impl StreamEvent {
    pub(crate) fn feed(self, assembler: &mut Assembler, on_delta: &mut dyn FnMut(Delta)) {
        assembler.apply(self, on_delta);
    }
}

impl FullResponse {
    /// Fold a non-streaming body into the same accumulator the SSE path uses, so both
    /// shapes produce identical messages.
    ///
    /// The caller supplies the accumulator so the identity a signature is stamped with
    /// (`issued_by`) is set in one place for both paths.
    pub fn assemble(self, mut assembler: Assembler) -> Completion {
        assembler.finish_body(self, &mut |_| {});
        assembler.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ModelConfig, Provider};
    use crate::llm::{Message, ToolSpec};

    fn fixtures() -> (ModelConfig, Provider) {
        let config: Config = serde_json::from_str(
            r#"{
              "providers": [{
                "name": "name",
                "api": "responses",
                "base_url": "https://api.openai.com/v1",
                "models": [{
                  "id": "gpt-5",
                  "reasoning": true,
                  "context_window": 400000,
                  "max_tokens": 32000
                }]
              }]
            }"#,
        )
        .unwrap();
        let (provider, model) = config.find("name/gpt-5").unwrap();
        (model.clone(), provider.clone())
    }

    /// The signature a thinking block carries for the test provider.
    fn signature(id: &str, encrypted: &str) -> String {
        let (model, provider) = fixtures();
        encode_signature(&StoredReasoning {
            format: ReasoningFormat::Summary,
            provider: provider.base_url,
            model: model.id,
            id: Some(id.into()),
            encrypted_content: Some(encrypted.into()),
        })
        .unwrap()
    }

    fn body(messages: &[Message], level: &str) -> serde_json::Value {
        let (model, provider) = fixtures();
        let tools = vec![ToolSpec {
            name: "read".into(),
            description: "read a file".into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        }];
        let request = Request {
            model: &model,
            provider: &provider,
            messages,
            tools: &tools,
            level,
            session_id: "session-id",
            cache_hints: true,
        };
        serde_json::to_value(build_request(&request, true)).unwrap()
    }

    #[test]
    fn sampling_overrides_follow_the_effective_effort_and_omit_unset_fields() {
        let (mut model, provider) = fixtures();
        model.sampling_params_by_thinking_level = serde_json::from_value(serde_json::json!({
            "off": {"temperature": 0.0},
            "high": {"temperature": 0.7, "top_p": 0.9}
        }))
        .unwrap();
        for (reasoning, level, temperature, top_p) in [
            (true, "high", Some(0.7), Some(0.9)),
            (true, "low", None, None),
            (true, "", Some(0.0), None),
            (false, "high", Some(0.0), None),
        ] {
            model.reasoning = reasoning;
            for stream in [false, true] {
                let request = Request {
                    model: &model,
                    provider: &provider,
                    messages: &[],
                    tools: &[],
                    level,
                    session_id: "sampling",
                    cache_hints: true,
                };
                let body = serde_json::to_value(build_request(&request, stream)).unwrap();
                assert_eq!(
                    body.get("temperature").and_then(|value| value.as_f64()),
                    temperature
                );
                assert_eq!(body.get("top_p").and_then(|value| value.as_f64()), top_p);
                assert_eq!(body.get("temperature").is_some(), temperature.is_some());
                assert_eq!(body.get("top_p").is_some(), top_p.is_some());
            }
        }
    }

    #[test]
    fn the_system_prompt_becomes_instructions_not_a_message() {
        let messages = vec![
            Message::System {
                content: "S".into(),
            },
            Message::user_text("hi"),
        ];
        let body = body(&messages, "high");
        assert_eq!(body["instructions"], "S");
        assert_eq!(body["input"].as_array().unwrap().len(), 1);
        assert_eq!(body["input"][0]["role"], "user");
        assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
    }

    #[test]
    fn a_tool_call_and_its_result_become_two_items() {
        let messages = vec![
            Message::user_text("read it"),
            Message::Assistant {
                content: vec![Block::ToolCall {
                    id: "call_1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "a.rs"}),
                }],
                stop_reason: Some(StopReason::ToolUse),
            },
            Message::Tool {
                status: crate::llm::ToolStatus::Success,
                images: Vec::new(),
                tool_call_id: "call_1".into(),
                name: "read".into(),
                content: "data".into(),
            },
        ];
        let body = body(&messages, "high");
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[1]["call_id"], "call_1");
        assert_eq!(input[1]["name"], "read");
        assert_eq!(input[1]["arguments"], r#"{"path":"a.rs"}"#);
        assert_eq!(input[2]["type"], "function_call_output");
        assert_eq!(input[2]["call_id"], "call_1");
        assert_eq!(input[2]["output"], "data");
    }

    #[test]
    fn thinking_is_replayed_with_its_encrypted_payload() {
        let messages = vec![Message::Assistant {
            content: vec![Block::Thinking {
                thinking: "because".into(),
                signature: Some(signature("rs_1", "blob")),
            }],
            stop_reason: None,
        }];
        let body = body(&messages, "high");
        let item = &body["input"][0];
        assert_eq!(item["type"], "reasoning");
        assert_eq!(item["id"], "rs_1");
        assert_eq!(item["encrypted_content"], "blob");
        assert_eq!(item["summary"][0]["text"], "because");
        assert_eq!(item["summary"][0]["type"], "summary_text");
    }

    #[test]
    fn a_signature_from_another_provider_or_model_is_not_replayed() {
        // `/model` can switch mid-session. The encrypted payload is only readable by the
        // model that produced it, so sending it elsewhere is rejected upstream — worse,
        // it is rejected with an error the user cannot act on. Dropping it loses context
        // the model no longer has anyway.
        let messages = vec![Message::Assistant {
            content: vec![Block::Thinking {
                thinking: "because".into(),
                signature: Some(
                    encode_signature(&StoredReasoning {
                        format: ReasoningFormat::Summary,
                        provider: "https://elsewhere.example/v1".into(),
                        model: "gpt-5".into(),
                        id: Some("rs_1".into()),
                        encrypted_content: Some("blob".into()),
                    })
                    .unwrap(),
                ),
            }],
            stop_reason: None,
        }];
        assert_eq!(
            body(&messages, "high")["input"].as_array().unwrap().len(),
            0
        );

        // Same host, different model: dropped too.
        let messages = vec![Message::Assistant {
            content: vec![Block::Thinking {
                thinking: "because".into(),
                signature: Some(
                    encode_signature(&StoredReasoning {
                        format: ReasoningFormat::Summary,
                        provider: "https://api.openai.com/v1".into(),
                        model: "gpt-4o".into(),
                        id: Some("rs_1".into()),
                        encrypted_content: Some("blob".into()),
                    })
                    .unwrap(),
                ),
            }],
            stop_reason: None,
        }];
        assert_eq!(
            body(&messages, "high")["input"].as_array().unwrap().len(),
            0
        );
    }

    #[test]
    fn a_foreign_signature_is_not_mistaken_for_one_of_ours() {
        // Anthropic signatures are opaque strings of their own; the prefix is what keeps
        // them from being parsed as ours (and vice versa: see `anthropic`).
        assert!(decode_signature("ErUBCkYIBRgCIkA=").is_none());
        assert!(decode_signature("pi-anthropic:{}").is_none());
        let ours = signature("rs_1", "blob");
        assert!(ours.starts_with(SIGNATURE_PREFIX));
        assert!(decode_signature(&ours).is_some());
    }

    #[test]
    fn thinking_without_a_signature_is_dropped_rather_than_faked() {
        let messages = vec![Message::Assistant {
            content: vec![Block::Thinking {
                thinking: "hmm".into(),
                signature: None,
            }],
            stop_reason: None,
        }];
        let body = body(&messages, "high");
        assert_eq!(body["input"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn the_request_is_stateless_and_asks_for_the_encrypted_reasoning() {
        let messages = vec![Message::user_text("hi")];
        let body = body(&messages, "high");
        assert_eq!(body["store"], false);
        assert_eq!(body["include"][0], "reasoning.encrypted_content");
        assert_eq!(body["prompt_cache_key"], "session-id");
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["reasoning"]["summary"], "auto");
        assert_eq!(body["max_output_tokens"], 32000);
        assert_eq!(body["stream"], true);
    }

    #[test]
    fn a_non_reasoning_model_sends_no_reasoning_field() {
        let config: Config = serde_json::from_str(
            r#"{"providers":[{"name":"n","api":"responses","base_url":"url",
                "models":[{"id":"m","reasoning":false,"max_tokens":1000}]}]}"#,
        )
        .unwrap();
        let (provider, model) = config.find("n/m").unwrap();
        let messages = vec![Message::user_text("hi")];
        let request = Request {
            model,
            provider,
            messages: &messages,
            tools: &[],
            level: "",
            session_id: "s",
            cache_hints: true,
        };
        let body = serde_json::to_value(build_request(&request, true)).unwrap();
        assert!(body.get("reasoning").is_none());
        assert!(body.get("include").is_none());
        // The minimum the API accepts, not the configured 1000.
        assert_eq!(body["max_output_tokens"], 1000);
    }

    #[test]
    fn a_tiny_output_budget_is_raised_to_the_api_minimum() {
        let config: Config = serde_json::from_str(
            r#"{"providers":[{"name":"n","api":"responses","base_url":"url",
                "models":[{"id":"m","max_tokens":4}]}]}"#,
        )
        .unwrap();
        let (provider, model) = config.find("n/m").unwrap();
        let messages = vec![Message::user_text("hi")];
        let request = Request {
            model,
            provider,
            messages: &messages,
            tools: &[],
            level: "",
            session_id: "s",
            cache_hints: true,
        };
        let body = serde_json::to_value(build_request(&request, true)).unwrap();
        assert_eq!(body["max_output_tokens"], MIN_OUTPUT_TOKENS);
    }

    #[test]
    fn tools_are_flat_with_no_function_envelope() {
        let messages = vec![Message::user_text("hi")];
        let body = body(&messages, "high");
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "read");
        assert!(body["tools"][0].get("function").is_none());
        assert_eq!(body["tool_choice"], "auto");
    }

    #[test]
    fn the_endpoint_is_appended_once() {
        assert_eq!(
            endpoint("https://api.openai.com/v1"),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            endpoint("https://api.openai.com/v1/"),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            endpoint("https://gateway/responses"),
            "https://gateway/responses"
        );
    }

    /// Feed a list of raw SSE payloads through the stream path.
    ///
    /// The deltas are collected as they arrive and compared with the assembled message, so
    /// a stream that dropped or duplicated a chunk fails here rather than in the UI.
    fn stream(events: &[&str]) -> Completion {
        let (model, provider) = fixtures();
        let mut assembler = Assembler::default();
        assembler.issued_by(&provider.base_url, &model.id);
        let mut text = String::new();
        let mut thinking = String::new();
        {
            let mut sink = |delta: Delta| match delta {
                Delta::Text(chunk) => text.push_str(&chunk),
                Delta::Thinking(chunk) => thinking.push_str(&chunk),
                Delta::Notice(_) | Delta::Retry(_) => {}
            };
            for json in events {
                let event = parse_frame(json).unwrap().expect("an event");
                event.feed(&mut assembler, &mut sink);
            }
        }
        let completion = assembler.finish();
        assert_eq!(
            completion.text(),
            text,
            "streamed text does not match the message"
        );
        assert_eq!(
            completion.message.thinking(),
            thinking.trim_end(),
            "streamed thinking does not match the message"
        );
        completion
    }

    #[test]
    fn a_streamed_answer_is_assembled_from_its_deltas() {
        let completion = stream(&[
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1"}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"think"}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"think"}],"encrypted_content":"blob"}}"#,
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"message","id":"msg_1"}}"#,
            r#"{"type":"response.output_text.delta","output_index":1,"delta":"hello"}"#,
            r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":10,"output_tokens":2,"input_tokens_details":{"cached_tokens":4}}}}"#,
        ]);
        assert_eq!(completion.stop_reason, StopReason::Stop);
        assert_eq!(completion.usage.cache_read, 4);
        assert_eq!(completion.usage.input, 6);
        let Message::Assistant { content, .. } = &completion.message else {
            panic!()
        };
        assert!(matches!(&content[0], Block::Thinking { thinking, .. } if thinking == "think"));
        assert!(matches!(&content[1], Block::Text { text } if text == "hello"));

        // Missing/partial deltas must still reach the UI when the whole item arrives.
        // An already-streamed item must not emit the same text twice.
        for prefix in ["", "thi", "think"] {
            let delta = serde_json::json!({"type":"response.reasoning_summary_text.delta","output_index":0,"delta":prefix}).to_string();
            let completion = stream(&[
                &delta,
                r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"think"}]}}"#,
                r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"message","content":[{"type":"output_text","text":"hello"}]}}"#,
                r#"{"type":"response.completed","response":{"status":"completed"}}"#,
            ]);
            assert_eq!(completion.message.thinking(), "think");
            assert_eq!(completion.text(), "hello");
        }
    }

    #[test]
    fn a_tool_call_streamed_in_pieces_parses_its_arguments() {
        let completion = stream(&[
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read","arguments":""}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"path\":\"a"}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":".rs\"}"}"#,
            r#"{"type":"response.function_call_arguments.done","output_index":0,"arguments":"{\"path\":\"a.rs\"}"}"#,
            r#"{"type":"response.completed","response":{"status":"completed"}}"#,
        ]);
        assert_eq!(completion.stop_reason, StopReason::ToolUse);
        let calls = completion.tool_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "call_1");
        assert_eq!(calls[0].1, "read");
        assert_eq!(calls[0].2, serde_json::json!({"path": "a.rs"}));
    }

    #[test]
    fn a_failed_response_reports_the_provider_reason() {
        let completion = stream(&[
            r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"server_error","message":"upstream exploded"}}}"#,
        ]);
        assert_eq!(completion.stop_reason, StopReason::Error);
        assert_eq!(
            completion.error.as_deref(),
            Some("server_error: upstream exploded")
        );
    }

    #[test]
    fn an_incomplete_response_is_a_length_cut_only_for_max_output_tokens() {
        let cut = stream(&[
            r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}"#,
        ]);
        assert_eq!(cut.stop_reason, StopReason::Length);
        let other = stream(&[
            r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"}}}"#,
        ]);
        assert_eq!(other.stop_reason, StopReason::Error);
    }

    #[test]
    fn a_non_streaming_body_produces_the_same_message_as_the_stream() {
        let json = r#"{
          "status": "completed",
          "usage": {"input_tokens": 10, "output_tokens": 3, "input_tokens_details": {"cached_tokens": 4}},
          "output": [
            {"type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": "think"}], "encrypted_content": "blob"},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hi there"}]},
            {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read", "arguments": "{\"path\":\"a.rs\"}"}
          ]
        }"#;
        let completion = serde_json::from_str::<FullResponse>(json)
            .unwrap()
            .assemble(Assembler::default());
        assert_eq!(completion.text(), "hi there");
        assert_eq!(completion.usage.cache_read, 4);
        let calls = completion.tool_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].2, serde_json::json!({"path": "a.rs"}));
        let Message::Assistant { content, .. } = &completion.message else {
            panic!()
        };
        assert!(
            matches!(&content[0], Block::Thinking { thinking, signature }
            if thinking == "think" && signature.as_deref().is_some_and(|s| s.contains("blob")))
        );
    }

    #[test]
    fn an_encrypted_payload_only_present_at_the_end_is_backfilled() {
        // Some gateways omit `encrypted_content` on the item and send it in the terminal
        // response; without the backfill the next turn could not replay the reasoning.
        let (model, provider) = fixtures();
        let mut assembler = Assembler::default();
        assembler.issued_by(&provider.base_url, &model.id);
        let mut sink = |_: Delta| {};
        for json in [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1"}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"think"}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"think"}]}}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"reasoning","id":"rs_1","encrypted_content":"late"}]}}"#,
        ] {
            parse_frame(json)
                .unwrap()
                .unwrap()
                .feed(&mut assembler, &mut sink);
        }
        let completion = assembler.finish();
        let Message::Assistant { content, .. } = &completion.message else {
            panic!()
        };
        let Block::Thinking { signature, .. } = &content[0] else {
            panic!()
        };
        let stored = decode_signature(signature.as_deref().unwrap()).unwrap();
        assert_eq!(stored.encrypted_content.as_deref(), Some("late"));
    }

    #[test]
    fn reasoning_summary_parts_stay_separated() {
        let completion = stream(&[
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1"}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"one"}"#,
            r#"{"type":"response.reasoning_summary_part.done","output_index":0}"#,
            r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"two"}"#,
            r#"{"type":"response.completed","response":{"status":"completed"}}"#,
        ]);
        let Message::Assistant { content, .. } = &completion.message else {
            panic!()
        };
        assert!(
            matches!(&content[0], Block::Thinking { thinking, .. } if thinking == "one\n\ntwo")
        );
    }

    #[test]
    fn hosted_search_is_declared_and_replayed_only_for_the_model_that_ran_it() {
        let (mut model, provider) = fixtures();
        model.search = true;
        let messages = vec![
            Message::user_text("hi"),
            Message::Assistant {
                content: vec![
                    Block::Hosted {
                        provider: provider.base_url.clone(),
                        model: model.id.clone(),
                        payload: serde_json::json!({
                            "type": "web_search_call",
                            "id": "ws_1",
                            "status": "completed",
                            "action": {"type": "search", "query": "pi"}
                        }),
                    },
                    Block::Hosted {
                        provider: "https://elsewhere.example".into(),
                        model: model.id.clone(),
                        payload: serde_json::json!({"type": "web_search_call", "id": "nope"}),
                    },
                    Block::Citation {
                        title: "docs".into(),
                        url: "https://example.com".into(),
                    },
                    Block::Text {
                        text: "answer".into(),
                    },
                ],
                stop_reason: Some(StopReason::Stop),
            },
        ];
        let req = Request {
            model: &model,
            provider: &provider,
            messages: &messages,
            tools: &[],
            level: "high",
            session_id: "s",
            cache_hints: false,
        };
        let body = serde_json::to_value(build_request(&req, false)).unwrap();
        assert_eq!(body["tools"][0]["type"], "web_search");
        let input = body["input"].as_array().unwrap();
        assert!(input.iter().any(|item| item["id"] == "ws_1"));
        assert!(!input.iter().any(|item| item["id"] == "nope"));
        assert!(!body.to_string().contains("example.com"));
    }

    #[test]
    fn a_search_call_is_stored_whole_and_is_not_a_local_tool() {
        let completion = stream(&[
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"web_search_call","id":"ws_1","status":"in_progress","action":{"type":"search","query":"pi"}}}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"web_search_call","id":"ws_1","status":"completed","action":{"type":"search","query":"pi"}}}"#,
            r#"{"type":"response.output_text.delta","output_index":1,"delta":"yes"}"#,
            r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"yes","annotations":[{"type":"url_citation","url":"https://example.com","title":"docs"}]}]}}"#,
            r#"{"type":"response.completed","response":{"status":"completed"}}"#,
        ]);
        assert!(completion.tool_calls().is_empty());
        assert_eq!(completion.stop_reason, StopReason::Stop);
        let Message::Assistant { content, .. } = &completion.message else {
            panic!()
        };
        assert!(
            matches!(&content[0], Block::Hosted { payload, .. } if payload["id"] == "ws_1" && payload["status"] == "completed")
        );
        let Block::Hosted { payload, .. } = &content[0] else {
            panic!()
        };
        assert_eq!(
            payload,
            &serde_json::json!({
                "type":"web_search_call", "id":"ws_1", "status":"completed",
                "action":{"type":"search", "query":"pi"}
            })
        );
        assert!(matches!(&content[1], Block::Text { text } if text == "yes"));
        assert!(
            matches!(&content[2], Block::Citation { url, title } if url == "https://example.com" && title == "docs")
        );
    }

    #[test]
    fn native_search_actions_round_trip_without_function_fields() {
        let (mut model, provider) = fixtures();
        model.search = true;
        for action in [
            serde_json::json!({"type":"search", "queries":["latest rust"], "sources":[{"type":"url", "url":"https://www.rust-lang.org"}]}),
            serde_json::json!({"type":"open_page", "url":"https://www.rust-lang.org"}),
            serde_json::json!({"type":"find_in_page", "url":"https://www.rust-lang.org", "pattern":"stable"}),
        ] {
            let item = serde_json::json!({
                "type":"web_search_call", "id":"ws_1", "status":"completed",
                "action":action, "results":[{"url":"https://www.rust-lang.org"}]
            });
            let mut assembler = Assembler::default();
            assembler.issued_by(&provider.base_url, &model.id);
            let response: FullResponse = serde_json::from_value(serde_json::json!({
                "status":"completed", "output":[item]
            }))
            .unwrap();
            let completion = response.assemble(assembler);
            assert!(completion.tool_calls().is_empty());
            let messages = [completion.message];
            let req = Request {
                provider: &provider,
                model: &model,
                messages: &messages,
                tools: &[],
                level: "high",
                session_id: "s",
                cache_hints: false,
            };
            let body = serde_json::to_value(build_request(&req, true)).unwrap();
            assert_eq!(body["input"], serde_json::json!([item]));
        }
    }
    /// The Responses API takes a tool output as a string *or* a content-item array; an image
    /// has to go out as the array, because a string cannot hold pixels.
    #[test]
    fn a_tool_result_with_an_image_uses_the_item_array_form() {
        use crate::llm::ToolStatus;
        let (model, provider) = fixtures();
        let tool = Message::Tool {
            tool_call_id: "call-1".into(),
            name: "read_image".into(),
            content: "[图片 4×4, 90 B]".into(),
            status: ToolStatus::Success,
            images: vec![crate::llm::Block::Image {
                media_type: "image/png".into(),
                data: "AAAA".into(),
            }],
        };
        let req = Request {
            model: &model,
            provider: &provider,
            messages: std::slice::from_ref(&tool),
            tools: &[],
            level: "high",
            session_id: "s",
            cache_hints: false,
        };
        let body = serde_json::to_value(build_request(&req, false)).unwrap();
        let output = &body["input"][0]["output"];
        assert!(output.is_array(), "an image forces the item array: {body}");
        assert_eq!(output[0]["type"], "input_text", "{body}");
        assert_eq!(output[1]["type"], "input_image", "{body}");

        // Text alone stays a plain string: the smaller payload, and the shape every tool
        // returned before images existed.
        let plain = Message::Tool {
            tool_call_id: "call-2".into(),
            name: "read".into(),
            content: "contents".into(),
            status: ToolStatus::Success,
            images: Vec::new(),
        };
        let req = Request {
            model: &model,
            provider: &provider,
            messages: std::slice::from_ref(&plain),
            tools: &[],
            level: "high",
            session_id: "s",
            cache_hints: false,
        };
        let body = serde_json::to_value(build_request(&req, false)).unwrap();
        assert!(body["input"][0]["output"].is_string(), "{body}");
    }

    #[test]
    fn terminal_response_backfills_text_and_multiple_tool_calls_without_duplication() {
        // Case 1: Only thinking was streamed, and the final `response.completed` carries both
        // reasoning and the assistant answer (the exact gateway behaviour reproduced locally).
        let completion = stream(&[
            r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"x"}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"reasoning","summary":[{"type":"summary_text","text":"x"}]},{"type":"message","role":"assistant","id":"m","content":[{"type":"output_text","text":"VISIBLE_CONTROL"}]}]}}"#,
        ]);
        assert_eq!(completion.stop_reason, StopReason::Stop);
        assert_eq!(completion.message.thinking(), "x");
        assert_eq!(completion.text(), "VISIBLE_CONTROL");

        // Case 2: Streamed thinking in slot 0, and `response.completed.output` omits the
        // reasoning item and only lists the message (position 0 must not overwrite reasoning).
        let completion = stream(&[
            r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"plan"}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"message","role":"assistant","id":"m","content":[{"type":"output_text","text":"final answer"}]}]}}"#,
        ]);
        assert_eq!(completion.message.thinking(), "plan");
        assert_eq!(completion.text(), "final answer");

        // Case 3: Message arrived in both `output_item.done` and `response.completed` — must
        // emit and retain the prose exactly once.
        let completion = stream(&[
            r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"plan"}"#,
            r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"message","role":"assistant","id":"m","content":[{"type":"output_text","text":"once"}]}}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"reasoning","summary":[{"type":"summary_text","text":"plan"}]},{"type":"message","role":"assistant","id":"m","content":[{"type":"output_text","text":"once"}]}]}}"#,
        ]);
        assert_eq!(completion.message.thinking(), "plan");
        assert_eq!(completion.text(), "once");

        // Case 4: Multiple tool calls where one streamed and one only appears in
        // `response.completed`, plus a late message — matched by call_id with no duplicates.
        let completion = stream(&[
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1"}}"#,
            r#"{"type":"response.reasoning_text.delta","output_index":0,"delta":"check files"}"#,
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read","arguments":"{\"path\":\"a.rs\"}"}}"#,
            r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read","status":"completed","arguments":"{\"path\":\"a.rs\"}"}}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read","status":"completed","arguments":"{\"path\":\"a.rs\"}"},{"type":"function_call","id":"fc_2","call_id":"call_2","name":"read","status":"completed","arguments":"{\"path\":\"b.rs\"}"}]}}"#,
        ]);
        assert_eq!(completion.stop_reason, StopReason::ToolUse);
        assert_eq!(completion.message.thinking(), "check files");
        let calls = completion.tool_calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "call_1");
        assert_eq!(calls[0].2, serde_json::json!({"path": "a.rs"}));
        assert_eq!(calls[1].0, "call_2");
        assert_eq!(calls[1].2, serde_json::json!({"path": "b.rs"}));
    }

    #[test]
    fn unfinished_function_call_in_completed_stream_is_rejected() {
        let mut assembler = Assembler::default();
        let mut sink = |_: Delta| {};
        for json in [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read","status":"in_progress","arguments":"{\"path\":\"a.rs\"}"}}"#,
            r#"{"type":"response.completed","response":{"status":"completed"}}"#,
        ] {
            parse_frame(json)
                .unwrap()
                .unwrap()
                .feed(&mut assembler, &mut sink);
        }
        let completion = assembler.finish_stream();
        assert_eq!(completion.stop_reason, StopReason::Error);
        assert!(completion.tool_calls().is_empty());
        assert!(completion.error.as_deref().unwrap().contains("未完成"));
    }

    #[test]
    fn encrypted_only_reasoning_and_plaintext_reasoning_replay_in_their_wire_formats() {
        let (model, provider) = fixtures();

        // Plaintext `reasoning_text` (e.g. DeepSeek Responses) must replay as `content` with
        // `reasoning_text`, not as `summary`.
        let mut ds_asm = Assembler::default();
        ds_asm.issued_by("https://api.deepseek.com", "deepseek-flash");
        let mut streamed_thinking = String::new();
        for json in [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_ds"}}"#,
            r#"{"type":"response.reasoning_text.delta","output_index":0,"delta":"step 1"}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_ds","content":[{"type":"reasoning_text","text":"step 1"}],"summary":[]}}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}]}}"#,
        ] {
            parse_frame(json)
                .unwrap()
                .unwrap()
                .feed(&mut ds_asm, &mut |d| {
                    if let Delta::Thinking(t) = d {
                        streamed_thinking.push_str(&t);
                    }
                });
        }
        assert_eq!(streamed_thinking, "step 1");
        let ds_done = ds_asm.finish_stream();
        assert_eq!(ds_done.message.thinking(), "step 1");
        let ds_provider = Provider {
            name: "ds".into(),
            api: "responses".into(),
            base_url: "https://api.deepseek.com".into(),
            ..Default::default()
        };
        let ds_model = ModelConfig {
            id: "deepseek-flash".into(),
            reasoning: true,
            ..Default::default()
        };
        let ds_messages = [
            Message::user_text("hi"),
            ds_done.message,
            Message::user_text("next"),
        ];
        let ds_body = serde_json::to_value(build_request(
            &Request {
                model: &ds_model,
                provider: &ds_provider,
                messages: &ds_messages,
                tools: &[],
                level: "high",
                session_id: "s",
                cache_hints: true,
            },
            true,
        ))
        .unwrap();
        assert_eq!(
            ds_body["input"][1],
            serde_json::json!({
                "type": "reasoning",
                "id": "rs_ds",
                "content": [{"type": "reasoning_text", "text": "step 1"}]
            })
        );
        assert!(ds_body.get("prompt_cache_key").is_none());
        assert!(ds_body.get("include").is_none());
        assert_eq!(ds_body["reasoning"], serde_json::json!({"effort": "high"}));

        // Disabling reasoning on official DeepSeek Responses must send `effort: "none"`.
        let mut off_model = ds_model;
        off_model.reasoning = false;
        let off_body = serde_json::to_value(build_request(
            &Request {
                model: &off_model,
                provider: &ds_provider,
                messages: &[Message::user_text("hi")],
                tools: &[],
                level: "high",
                session_id: "s",
                cache_hints: true,
            },
            true,
        ))
        .unwrap();
        assert_eq!(off_body["reasoning"], serde_json::json!({"effort": "none"}));

        // Encrypted-only reasoning (empty summary) must survive assembly and replay with
        // an empty `summary: []` and its `encrypted_content`.
        let mut enc_asm = Assembler::default();
        enc_asm.issued_by(&provider.base_url, &model.id);
        let completion = serde_json::from_str::<FullResponse>(
            r#"{"status":"completed","output":[{"type":"reasoning","id":"rs_enc","summary":[],"encrypted_content":"opaque"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]}"#,
        )
        .unwrap()
        .assemble(enc_asm);
        let messages = [completion.message];
        let body = body(&messages, "high");
        assert_eq!(
            body["input"][0],
            serde_json::json!({
                "type": "reasoning",
                "id": "rs_enc",
                "summary": [],
                "encrypted_content": "opaque"
            })
        );
    }
}
