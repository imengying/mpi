//! Anthropic Messages API.
//!
//! Prompt caching is explicit here: `cache_control` breakpoints go on the system
//! prompt, the last tool definition and the last content block of the conversation.
//! Anthropic allows four, so three is safely inside the limit — and it makes the
//! "system prompt must not change between turns" rule load-bearing.

use serde::{Deserialize, Serialize};

use super::{Block, Completion, Delta, LlmError, Message, Request, StopReason, plan_thinking};
use crate::config::Usage;

const ANTHROPIC_VERSION: &str = "2023-06-01";

#[derive(Debug, Clone, Serialize)]
struct CacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl: Option<&'static str>,
}

impl CacheControl {
    fn ephemeral(long: bool) -> Self {
        CacheControl {
            kind: "ephemeral",
            ttl: long.then_some("1h"),
        }
    }
}

/// Where an image block's bytes come from.
#[derive(Debug, Clone, Serialize)]
struct ImageSource {
    #[serde(rename = "type")]
    kind: &'static str,
    media_type: String,
    data: String,
}

impl ImageSource {
    fn base64(media_type: &str, data: &str) -> Self {
        ImageSource {
            kind: "base64",
            media_type: media_type.to_string(),
            data: data.to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OutBlock {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// An image block. Anthropic takes base64 in a nested `source` object, unlike OpenAI's
    /// single data-URI string.
    Image {
        source: ImageSource,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        tool_use_id: String,
        /// A string, or an array of blocks when the result carries images.
        ///
        /// Anthropic accepts both shapes for this field. A tool that reads a picture has to
        /// hand over the pixels, and a string cannot hold them; everything else stays a plain
        /// string, which is the shape every tool returned before images existed.
        content: ToolResultBody,
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// A search the model ran. Replayed as the block Anthropic sent, never as a local tool.
    ServerToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    WebSearchToolResult {
        tool_use_id: String,
        content: serde_json::Value,
    },
}

/// The `content` of a tool result: text alone, or text plus images.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
enum ToolResultBody {
    Text(String),
    Blocks(Vec<OutBlock>),
}

impl ToolResultBody {
    /// Text alone stays a string; anything with an image becomes the block array.
    fn from(message: &Message) -> Self {
        let Message::Tool { images, .. } = message else {
            return ToolResultBody::Text(message.text());
        };
        if images.is_empty() {
            return ToolResultBody::Text(message.text());
        }
        let mut blocks = vec![OutBlock::Text {
            text: message.text(),
            cache_control: None,
        }];
        for block in images {
            if let crate::llm::Block::Image { media_type, data } = block {
                blocks.push(OutBlock::Image {
                    source: ImageSource::base64(media_type, data),
                });
            }
        }
        ToolResultBody::Blocks(blocks)
    }
}

#[derive(Debug, Clone, Serialize)]
struct OutMessage {
    role: &'static str,
    content: Vec<OutBlock>,
}

#[derive(Debug, Clone, Serialize)]
struct SystemBlock {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Debug, Clone, Serialize)]
struct ToolDef {
    name: String,
    description: String,
    input_schema: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

/// A function tool, or the hosted web search. Untagged so a function tool keeps the
/// bytes it had before search existed — that list is a cache prefix.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
enum ToolEntry {
    Function(ToolDef),
    WebSearch {
        #[serde(rename = "type")]
        kind: &'static str,
        name: &'static str,
        max_uses: u32,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct ThinkingConfig {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    budget_tokens: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
struct OutputConfig {
    effort: String,
}

#[derive(Debug, Serialize)]
pub struct MessagesRequest {
    pub model: String,
    pub max_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<Vec<SystemBlock>>,
    messages: Vec<OutMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ToolEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<ToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfig>,
    pub stream: bool,
}

#[derive(Debug, Serialize)]
struct ToolChoice {
    #[serde(rename = "type")]
    kind: &'static str,
}

impl MessagesRequest {
    pub(crate) fn prohibit_tools(&mut self) {
        if !self.tools.is_empty() {
            self.tool_choice = Some(ToolChoice { kind: "none" });
        }
    }
}

pub fn build_request(req: &Request<'_>) -> MessagesRequest {
    let model = req.model;
    let provider = req.provider;
    let compat = provider.compat(model);
    let max_tokens = model.max_tokens();
    let plan = plan_thinking(model, req.level, max_tokens);
    // The API max_tokens includes both thinking and the visible answer.
    let thinking_budget = plan
        .budget_tokens
        .map(|b| b.min(max_tokens.saturating_sub(1024)));

    let mut system = None;
    let mut messages: Vec<OutMessage> = Vec::new();
    let mut pending_results: Vec<OutBlock> = Vec::new();
    let cache = CacheControl::ephemeral(compat.supports_long_cache);

    for message in req.messages {
        match message {
            Message::System { content } => {
                // Breakpoint 1: the system prompt. It must be byte-identical every
                // turn, which is why cwd/time/model never live here.
                system = Some(vec![SystemBlock {
                    kind: "text",
                    text: content.clone(),
                    cache_control: req.cache_hints.then(|| cache.clone()),
                }]);
            }
            Message::User { content: blocks } => {
                flush_results(&mut messages, &mut pending_results);
                messages.push(OutMessage {
                    role: "user",
                    content: blocks
                        .iter()
                        .filter_map(|block| match block {
                            Block::Text { text } => Some(OutBlock::Text {
                                text: text.clone(),
                                cache_control: None,
                            }),
                            Block::Image { media_type, data } => Some(OutBlock::Image {
                                source: ImageSource::base64(media_type, data),
                            }),
                            _ => None,
                        })
                        .collect(),
                });
            }
            Message::Assistant {
                content: blocks, ..
            } => {
                flush_results(&mut messages, &mut pending_results);
                let mut out = Vec::new();
                for block in blocks {
                    match block {
                        Block::Text { text } => out.push(OutBlock::Text {
                            text: text.clone(),
                            cache_control: None,
                        }),
                        Block::Thinking {
                            thinking,
                            signature,
                        } => {
                            // Interrupted previews and Responses signatures are not valid
                            // Anthropic thinking blocks. Keep them in the transcript only.
                            if let Some(signature) = signature.as_ref().filter(|sig| {
                                !sig.is_empty()
                                    && !sig.starts_with(crate::llm::responses::SIGNATURE_PREFIX)
                            }) {
                                out.push(OutBlock::Thinking {
                                    thinking: thinking.clone(),
                                    signature: signature.clone(),
                                });
                            }
                        }
                        Block::RedactedThinking { data } => {
                            out.push(OutBlock::RedactedThinking { data: data.clone() });
                        }
                        Block::ToolCall {
                            id,
                            name,
                            arguments,
                        } => out.push(OutBlock::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            input: arguments.clone(),
                        }),
                        Block::Hosted {
                            provider: origin,
                            model: origin_model,
                            payload,
                        } => {
                            // Only the provider and model that ran the search can be sent
                            // the block back. A different model would be handed a tool id
                            // it never issued.
                            if origin == &provider.base_url
                                && origin_model == &model.id
                                && let Some(block) = hosted_out(payload)
                            {
                                out.push(block);
                            }
                        }
                        // Citations are for the transcript. The model already saw them.
                        Block::Citation { .. } | Block::Image { .. } => {}
                    }
                }
                if let Some(notice) = message.output_limit_notice() {
                    out.push(OutBlock::Text {
                        text: notice.into(),
                        cache_control: None,
                    });
                }
                if !out.is_empty() {
                    messages.push(OutMessage {
                        role: "assistant",
                        content: out,
                    });
                }
            }
            Message::Tool {
                tool_call_id,
                status,
                ..
            } => {
                // Tool results are user-role blocks in the Anthropic shape, and all of
                // them for one turn have to arrive together.
                pending_results.push(OutBlock::ToolResult {
                    tool_use_id: tool_call_id.clone(),
                    content: ToolResultBody::from(message),
                    is_error: *status != super::ToolStatus::Success,
                    cache_control: None,
                });
            }
        }
    }
    flush_results(&mut messages, &mut pending_results);

    // Breakpoint 3: the very end of the conversation, so the whole history is cached.
    if req.cache_hints
        && let Some(last) = messages.last_mut()
        && let Some(block) = last.content.last_mut()
    {
        match block {
            OutBlock::Text { cache_control, .. } | OutBlock::ToolResult { cache_control, .. } => {
                *cache_control = Some(cache)
            }
            _ => {}
        }
    }

    let mut tools: Vec<ToolEntry> = req
        .tools
        .iter()
        .enumerate()
        .map(|(index, tool)| {
            ToolEntry::Function(ToolDef {
                name: tool.name.clone(),
                description: tool.description.clone(),
                input_schema: tool.parameters.clone(),
                // Breakpoint 2: the tool list is stable, so it is a reliable boundary.
                cache_control: (req.cache_hints && index + 1 == req.tools.len())
                    .then(|| CacheControl::ephemeral(compat.supports_long_cache)),
            })
        })
        .collect();
    if model.search {
        // After the function tools, so the cache breakpoint on the last of them does not move.
        tools.push(ToolEntry::WebSearch {
            kind: "web_search_20250305",
            name: "web_search",
            max_uses: 5,
        });
    }

    let (thinking, output_config) = if compat.deepseek_messages {
        // DeepSeek defaults to thinking enabled (`high`) when `thinking` is absent and
        // reads effort from `output_config.effort` rather than `budget_tokens`.
        match plan.effort {
            Some(effort) => (
                Some(ThinkingConfig {
                    kind: "enabled",
                    budget_tokens: None,
                }),
                Some(OutputConfig { effort }),
            ),
            None => (
                Some(ThinkingConfig {
                    kind: "disabled",
                    budget_tokens: None,
                }),
                None,
            ),
        }
    } else {
        (
            thinking_budget.map(|budget_tokens| ThinkingConfig {
                kind: "enabled",
                budget_tokens: Some(budget_tokens),
            }),
            None,
        )
    };

    MessagesRequest {
        model: model.id.clone(),
        max_tokens,
        system,
        messages,
        tools,
        tool_choice: None,
        thinking,
        output_config,
        stream: true,
    }
}

fn flush_results(messages: &mut Vec<OutMessage>, pending: &mut Vec<OutBlock>) {
    if pending.is_empty() {
        return;
    }
    messages.push(OutMessage {
        role: "user",
        content: std::mem::take(pending),
    });
}

/// A stored search block, turned back into the shape Anthropic will accept.
fn hosted_out(payload: &serde_json::Value) -> Option<OutBlock> {
    match payload.get("type").and_then(|value| value.as_str()) {
        Some("server_tool_use") => Some(OutBlock::ServerToolUse {
            id: payload
                .get("id")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
            name: payload
                .get("name")
                .and_then(|value| value.as_str())
                .unwrap_or("web_search")
                .to_string(),
            input: payload
                .get("input")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
        }),
        Some("web_search_tool_result") => Some(OutBlock::WebSearchToolResult {
            tool_use_id: payload
                .get("tool_use_id")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
            content: payload
                .get("content")
                .cloned()
                .unwrap_or_else(|| serde_json::json!([])),
        }),
        _ => None,
    }
}

pub fn endpoint(base_url: &str) -> String {
    // A base URL that already carries the version keeps it: `…/v1` plus `/messages` is the
    // same endpoint as `…` plus `/v1/messages`, and writing `/v1/v1/messages` is not.
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        return format!("{trimmed}/messages");
    }
    crate::llm::client::endpoint(base_url, "/v1/messages")
}

// ---------------------------------------------------------------------------
// Streaming
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct StreamEvent {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    message: Option<WireMessage>,
    #[serde(default)]
    content_block: Option<WireBlock>,
    #[serde(default)]
    delta: Option<WireDelta>,
    #[serde(default)]
    usage: Option<WireUsage>,
    #[serde(default)]
    error: Option<WireError>,
}

#[derive(Debug, Deserialize)]
struct WireError {
    #[serde(default)]
    message: String,
}

#[derive(Debug, Deserialize)]
struct WireMessage {
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Debug, Default, Deserialize)]
struct WireUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct WireBlock {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    signature: Option<String>,
    #[serde(default)]
    data: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    /// `tool_use` or `server_tool_use`. Absent on text and thinking.
    #[serde(rename = "type", default)]
    block_type: Option<String>,
    #[serde(default)]
    input: Option<serde_json::Value>,
    #[serde(default)]
    tool_use_id: Option<String>,
    #[serde(default)]
    content: Option<serde_json::Value>,
    #[serde(default)]
    citations: Vec<WireCitation>,
}

#[derive(Debug, Clone, Deserialize)]
struct WireCitation {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct WireDelta {
    #[serde(default)]
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    signature: Option<String>,
    #[serde(default)]
    partial_json: Option<String>,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    citation: Option<WireCitation>,
}

#[derive(Debug, Clone)]
enum Partial {
    Text(String),
    Thinking {
        text: String,
        signature: Option<String>,
    },
    RedactedThinking(String),
    ToolUse {
        id: String,
        name: String,
        json: String,
    },
    /// A search block, kept whole so the next turn can send it back.
    Hosted {
        kind: String,
        id: String,
        name: String,
        json: String,
        tool_use_id: String,
        content: Option<serde_json::Value>,
    },
}

impl Partial {
    fn into_block(self, provider: &str, model: &str) -> Option<Block> {
        match self {
            Partial::Text(text) => (!text.is_empty()).then_some(Block::Text { text }),
            Partial::Thinking { text, signature } => {
                // With display omitted, the signature carries all of the reasoning.
                (!text.is_empty() || signature.as_ref().is_some_and(|sig| !sig.is_empty()))
                    .then_some(Block::Thinking {
                        thinking: text,
                        signature,
                    })
            }
            Partial::RedactedThinking(data) => Some(Block::RedactedThinking { data }),
            Partial::ToolUse { id, name, json } => {
                let arguments = if json.trim().is_empty() {
                    serde_json::Value::Object(serde_json::Map::new())
                } else {
                    serde_json::from_str(&json).unwrap_or(serde_json::Value::String(json))
                };
                Some(Block::ToolCall {
                    id,
                    name,
                    arguments,
                })
            }
            Partial::Hosted {
                kind,
                id,
                name,
                json,
                tool_use_id,
                content,
            } => {
                let payload = if kind == "web_search_tool_result" {
                    serde_json::json!({
                        "type": kind,
                        "tool_use_id": tool_use_id,
                        "content": content.unwrap_or_else(|| serde_json::json!([])),
                    })
                } else {
                    let input = if json.trim().is_empty() {
                        serde_json::json!({})
                    } else {
                        serde_json::from_str::<serde_json::Value>(&json)
                            .unwrap_or_else(|_| serde_json::json!({}))
                    };
                    serde_json::json!({ "type": kind, "id": id, "name": name, "input": input })
                };
                Some(Block::Hosted {
                    provider: provider.to_string(),
                    model: model.to_string(),
                    payload,
                })
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct Assembler {
    blocks: Vec<Partial>,
    citations: Vec<(String, String)>,
    search_notice: crate::llm::SearchNotice,
    usage: Usage,
    stop_reason: Option<String>,
    saw_message_stop: bool,
    error: Option<String>,
    /// Where a search block was issued, so the next turn only sends it back to that model.
    provider: String,
    model: String,
}

impl Assembler {
    pub fn issued_by(&mut self, provider: &str, model: &str) {
        self.provider = provider.to_string();
        self.model = model.to_string();
    }

    fn note_search(&mut self, on_delta: &mut dyn FnMut(Delta)) {
        self.search_notice.announce(on_delta);
    }

    fn record_citations(&mut self, citations: &[WireCitation]) {
        for citation in citations {
            let Some(url) = citation.url.clone().filter(|url| !url.is_empty()) else {
                continue;
            };
            if self.citations.iter().any(|(have, _)| have == &url) {
                continue;
            }
            self.citations
                .push((url, citation.title.clone().unwrap_or_default()));
        }
    }

    fn slot(&mut self, index: usize) -> &mut Partial {
        while self.blocks.len() <= index {
            self.blocks.push(Partial::Text(String::new()));
        }
        &mut self.blocks[index]
    }

    fn start(&mut self, index: usize, block: &WireBlock) {
        while self.blocks.len() <= index {
            self.blocks.push(Partial::Text(String::new()));
        }
        self.blocks[index] = match block.block_type.as_deref() {
            Some("redacted_thinking") => {
                Partial::RedactedThinking(block.data.clone().unwrap_or_default())
            }
            Some("server_tool_use") => Partial::Hosted {
                kind: "server_tool_use".into(),
                id: block.id.clone().unwrap_or_default(),
                name: block.name.clone().unwrap_or_else(|| "web_search".into()),
                json: String::new(),
                tool_use_id: String::new(),
                content: None,
            },
            Some("web_search_tool_result") => Partial::Hosted {
                kind: "web_search_tool_result".into(),
                id: String::new(),
                name: String::new(),
                json: String::new(),
                tool_use_id: block.tool_use_id.clone().unwrap_or_default(),
                content: block.content.clone(),
            },
            _ if block.thinking.is_some() || block.signature.is_some() => Partial::Thinking {
                text: block.thinking.clone().unwrap_or_default(),
                signature: block.signature.clone(),
            },
            _ if block.id.is_some() && block.name.is_some() => Partial::ToolUse {
                id: String::new(),
                name: String::new(),
                json: String::new(),
            },
            _ => Partial::Text(String::new()),
        };
    }

    pub fn feed(&mut self, event: StreamEvent, on_delta: &mut dyn FnMut(Delta)) {
        match event.kind.as_str() {
            "error" => {
                self.error = Some(
                    event
                        .error
                        .map(|e| e.message)
                        .unwrap_or_else(|| "上游返回未知错误".into()),
                );
            }
            "message_start" => {
                if let Some(message) = &event.message {
                    if let Some(usage) = &message.usage {
                        self.set_usage(usage);
                    }
                    if let Some(reason) = &message.stop_reason {
                        self.stop_reason = Some(reason.clone());
                    }
                }
            }
            "content_block_start" => {
                if let (Some(index), Some(block)) = (event.index, &event.content_block) {
                    let hosted = matches!(
                        block.block_type.as_deref(),
                        Some("server_tool_use") | Some("web_search_tool_result")
                    );
                    self.record_citations(&block.citations);
                    self.start(index, block);
                    if let Some(id) = block.id.clone()
                        && let Partial::ToolUse { id: slot, .. } = &mut self.blocks[index]
                    {
                        *slot = id;
                    }
                    if let Some(name) = block.name.clone()
                        && let Partial::ToolUse { name: slot, .. } = &mut self.blocks[index]
                    {
                        *slot = name;
                    }
                    if hosted {
                        self.note_search(on_delta);
                    }
                }
            }
            "content_block_delta" => {
                let (Some(index), Some(delta)) = (event.index, event.delta) else {
                    return;
                };
                if delta.kind.as_deref() == Some("citations_delta")
                    && let Some(citation) = delta.citation.clone()
                {
                    self.record_citations(std::slice::from_ref(&citation));
                    self.note_search(on_delta);
                }
                let slot = self.slot(index);
                // `delta.kind` is redundant with which key is present, but it guards
                // against a frame that carries an unexpected payload.
                let kind = delta.kind.as_deref();
                if kind == Some("thinking_delta")
                    && let Some(thinking) = delta.thinking
                {
                    if let Partial::Thinking { text, .. } = slot {
                        text.push_str(&thinking);
                    }
                    on_delta(Delta::Thinking(thinking));
                }
                if let Some(text) = delta.text {
                    if let Partial::Text(current) = slot {
                        current.push_str(&text);
                    }
                    on_delta(Delta::Text(text));
                } else if let Some(signature) = delta.signature {
                    if let Partial::Thinking {
                        signature: slot, ..
                    } = slot
                    {
                        *slot = Some(signature);
                    }
                } else if let Some(json) = delta.partial_json {
                    match slot {
                        Partial::ToolUse { json: slot, .. }
                        | Partial::Hosted { json: slot, .. } => {
                            slot.push_str(&json);
                        }
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(delta) = event.delta
                    && let Some(reason) = delta.stop_reason
                {
                    self.stop_reason = Some(reason);
                }
                if let Some(usage) = &event.usage {
                    self.set_usage(usage);
                }
            }
            "message_stop" => self.saw_message_stop = true,
            _ => {}
        }
    }

    fn set_usage(&mut self, usage: &WireUsage) {
        // Anthropic reports cumulative numbers, so later events overwrite earlier
        // ones rather than summing.
        if usage.input_tokens > 0
            || usage.cache_read_input_tokens > 0
            || usage.cache_creation_input_tokens > 0
        {
            self.usage.input = usage.input_tokens;
            self.usage.cache_read = usage.cache_read_input_tokens;
            self.usage.cache_write = usage.cache_creation_input_tokens;
        }
        if usage.output_tokens > 0 {
            self.usage.output = usage.output_tokens;
        }
    }

    pub fn finish(self) -> Completion {
        let provider = self.provider.clone();
        let model = self.model.clone();
        let mut content: Vec<Block> = self
            .blocks
            .into_iter()
            .filter_map(|block| block.into_block(&provider, &model))
            .collect();
        for (url, title) in self.citations {
            content.push(Block::Citation { url, title });
        }
        if let Some(message) = self.error {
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
        let stop_reason = match self.stop_reason.as_deref() {
            Some("tool_use") => StopReason::ToolUse,
            Some("max_tokens") => StopReason::Length,
            // The model paused mid-search. The same assistant message goes back as-is;
            // there is no local tool result to invent.
            Some("pause_turn") => StopReason::Pause,
            _ => {
                if content.iter().any(|b| matches!(b, Block::ToolCall { .. })) {
                    StopReason::ToolUse
                } else {
                    StopReason::Stop
                }
            }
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
        let confirmed = self.saw_message_stop
            && matches!(
                self.stop_reason.as_deref(),
                Some(
                    "end_turn"
                        | "stop_sequence"
                        | "tool_use"
                        | "max_tokens"
                        | "pause_turn"
                        | "refusal"
                )
            );
        let completion = self.finish();
        if completion.error.is_some() {
            return completion.checked();
        }
        if !confirmed {
            return completion.failed("流式响应未收到完整的 message_stop 和 stop_reason");
        }
        completion.checked()
    }
}

/// Parse `event:`/`data:` pairs. Returns the event name and decoded payload.
pub fn parse_event(
    event_name: Option<&str>,
    payload: &str,
) -> Result<Option<StreamEvent>, LlmError> {
    let trimmed = payload.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut value: serde_json::Value = serde_json::from_str(trimmed).map_err(|err| {
        LlmError::Decode(format!(
            "{err}: {}",
            crate::util::truncate(trimmed, 300, "…")
        ))
    })?;
    if let Some(name) = event_name
        && value.get("type").is_none()
        && let Some(object) = value.as_object_mut()
    {
        object.insert("type".into(), serde_json::Value::String(name.to_string()));
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(|err| LlmError::Decode(err.to_string()))
}

/// Headers shared by streaming and non-streaming requests.
pub fn headers(api_key: &str, long_cache: bool) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("x-api-key", api_key.to_string()),
        ("anthropic-version", ANTHROPIC_VERSION.to_string()),
        ("content-type", "application/json".to_string()),
    ];
    if long_cache {
        headers.push((
            "anthropic-beta",
            "extended-cache-ttl-2025-04-11".to_string(),
        ));
    }
    headers
}

/// Non-streaming response shape, used for compaction requests that do not need to be
/// rendered token by token.
#[derive(Debug, Deserialize)]
pub struct FullResponse {
    #[serde(default)]
    content: Vec<WireBlock>,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    usage: Option<WireUsage>,
    #[serde(default)]
    error: Option<WireError>,
}

impl FullResponse {
    pub fn assemble(self, provider: &str, model: &str) -> Completion {
        let usage = self
            .usage
            .as_ref()
            .map(|u| Usage {
                input: u.input_tokens,
                output: u.output_tokens,
                cache_read: u.cache_read_input_tokens,
                cache_write: u.cache_creation_input_tokens,
            })
            .unwrap_or_default();
        if let Some(error) = self.error {
            return Completion {
                message: Message::Assistant {
                    content: Vec::new(),
                    stop_reason: Some(StopReason::Error),
                },
                usage,
                stop_reason: StopReason::Error,
                error: Some(error.message),
            };
        }
        let mut content = Vec::new();
        for block in self.content {
            if block.block_type.as_deref() == Some("redacted_thinking") {
                content.push(Block::RedactedThinking {
                    data: block.data.unwrap_or_default(),
                });
                continue;
            }
            if matches!(
                block.block_type.as_deref(),
                Some("server_tool_use") | Some("web_search_tool_result")
            ) {
                let payload = match block.block_type.as_deref() {
                    Some("web_search_tool_result") => serde_json::json!({
                        "type": "web_search_tool_result",
                        "tool_use_id": block.tool_use_id,
                        "content": block.content,
                    }),
                    _ => serde_json::json!({
                        "type": "server_tool_use",
                        "id": block.id,
                        "name": block.name,
                        "input": block.input.unwrap_or_else(|| serde_json::json!({})),
                    }),
                };
                content.push(Block::Hosted {
                    provider: provider.to_string(),
                    model: model.to_string(),
                    payload,
                });
                continue;
            }
            if let Some(thinking) = block.thinking {
                content.push(Block::Thinking {
                    thinking,
                    signature: block.signature,
                });
            } else if let Some(text) = block.text {
                content.push(Block::Text { text });
                for citation in block.citations {
                    if let Some(url) = citation.url.filter(|url| !url.is_empty()) {
                        content.push(Block::Citation {
                            url,
                            title: citation.title.unwrap_or_default(),
                        });
                    }
                }
            } else if let (Some(id), Some(name)) = (block.id, block.name) {
                let arguments = block
                    .input
                    .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));
                content.push(Block::ToolCall {
                    id,
                    name,
                    arguments,
                });
            }
        }
        let stop_reason = match self.stop_reason.as_deref() {
            Some("tool_use") => StopReason::ToolUse,
            Some("max_tokens") => StopReason::Length,
            Some("pause_turn") => StopReason::Pause,
            _ => StopReason::Stop,
        };
        Completion {
            message: Message::Assistant {
                content,
                stop_reason: Some(stop_reason),
            },
            usage,
            stop_reason,
            error: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ModelConfig, Provider};

    fn fixtures() -> (ModelConfig, Provider) {
        let model: ModelConfig = serde_json::from_str(
            r#"{"id":"claude-x","reasoning":true,"max_tokens":16000,"thinking_levels":["low","high"]}"#,
        )
        .unwrap();
        let provider: Provider = serde_json::from_str(r#"{"name":"a","api":"messages"}"#).unwrap();
        (model, provider)
    }

    #[test]
    fn cache_breakpoints_land_on_system_tools_and_the_last_block() {
        let (model, provider) = fixtures();
        let tools = vec![
            crate::llm::ToolSpec {
                name: "read".into(),
                description: "r".into(),
                parameters: serde_json::json!({}),
            },
            crate::llm::ToolSpec {
                name: "write".into(),
                description: "w".into(),
                parameters: serde_json::json!({}),
            },
        ];
        let messages = vec![
            Message::System {
                content: "system".into(),
            },
            Message::user_text("hello"),
        ];
        let req = Request {
            model: &model,
            provider: &provider,
            messages: &messages,
            tools: &tools,
            level: "high",
            session_id: "s",
            cache_hints: true,
        };
        let body = serde_json::to_value(build_request(&req)).unwrap();
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert!(body["tools"][0]["cache_control"].is_null());
        assert_eq!(body["tools"][1]["cache_control"]["type"], "ephemeral");
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
    }

    #[test]
    fn thinking_budget_is_part_of_the_total_output_budget() {
        let (model, provider) = fixtures();
        let messages = vec![Message::user_text("hi")];
        let req = Request {
            model: &model,
            provider: &provider,
            messages: &messages,
            tools: &[],
            level: "high",
            session_id: "s",
            cache_hints: false,
        };
        let body = serde_json::to_value(build_request(&req)).unwrap();
        let budget = body["thinking"]["budget_tokens"].as_u64().unwrap();
        assert_eq!(budget, 8000);
        assert_eq!(body["max_tokens"], 16000);
    }

    #[test]
    fn deepseek_messages_sends_explicit_thinking_and_output_config_effort() {
        let model: ModelConfig = serde_json::from_str(
            r#"{"id":"deepseek-flash","reasoning":true,"max_tokens":64000,"thinking_levels":["low","high","max"]}"#,
        )
        .unwrap();
        let provider: Provider = serde_json::from_str(
            r#"{"name":"ds","api":"messages","base_url":"https://api.deepseek.com/anthropic"}"#,
        )
        .unwrap();
        let messages = vec![Message::user_text("hi")];

        let enabled = serde_json::to_value(build_request(&Request {
            model: &model,
            provider: &provider,
            messages: &messages,
            tools: &[],
            level: "max",
            session_id: "s",
            cache_hints: false,
        }))
        .unwrap();
        assert_eq!(enabled["thinking"], serde_json::json!({"type": "enabled"}));
        assert_eq!(
            enabled["output_config"],
            serde_json::json!({"effort": "max"})
        );

        let mut non_reasoning = model;
        non_reasoning.reasoning = false;
        let disabled = serde_json::to_value(build_request(&Request {
            model: &non_reasoning,
            provider: &provider,
            messages: &messages,
            tools: &[],
            level: "high",
            session_id: "s",
            cache_hints: false,
        }))
        .unwrap();
        assert_eq!(
            disabled["thinking"],
            serde_json::json!({"type": "disabled"})
        );
        assert!(disabled.get("output_config").is_none());
    }

    #[test]
    fn a_non_reasoning_model_sends_no_thinking_block() {
        let (mut model, provider) = fixtures();
        model.reasoning = false;
        let messages = vec![Message::user_text("hi")];
        let req = Request {
            model: &model,
            provider: &provider,
            messages: &messages,
            tools: &[],
            level: "high",
            session_id: "s",
            cache_hints: false,
        };
        let body = serde_json::to_value(build_request(&req)).unwrap();
        assert!(body["thinking"].is_null());
        assert_eq!(body["max_tokens"], 16000);
    }

    #[test]
    fn interrupted_and_foreign_thinking_do_not_poison_the_next_request() {
        let (model, provider) = fixtures();
        for signature in [
            None,
            Some(String::new()),
            Some(format!("{}opaque", crate::llm::responses::SIGNATURE_PREFIX)),
        ] {
            for answer in [None, Some("已写出的回答")] {
                let mut content = vec![Block::Thinking {
                    thinking: "未完成的推理".into(),
                    signature: signature.clone(),
                }];
                if let Some(text) = answer {
                    content.push(Block::Text { text: text.into() });
                }
                let messages = [
                    Message::user_text("开始"),
                    Message::Assistant {
                        content,
                        stop_reason: Some(StopReason::Aborted),
                    },
                    Message::user_text("继续"),
                ];
                let body = serde_json::to_value(build_request(&Request {
                    model: &model,
                    provider: &provider,
                    messages: &messages,
                    tools: &[],
                    level: "high",
                    session_id: "s",
                    cache_hints: false,
                }))
                .unwrap();
                let mut expected = vec![serde_json::json!({
                    "role":"user", "content":[{"type":"text", "text":"开始"}]
                })];
                if let Some(text) = answer {
                    expected.push(serde_json::json!({
                        "role":"assistant", "content":[{"type":"text", "text":text}]
                    }));
                }
                expected.push(serde_json::json!({
                    "role":"user", "content":[{"type":"text", "text":"继续"}]
                }));
                assert_eq!(body["messages"], serde_json::json!(expected));
                assert_eq!(messages[1].thinking(), "未完成的推理");
            }
        }
    }

    #[test]
    fn signed_and_redacted_thinking_survive_stream_storage_and_tool_replay() {
        let (model, provider) = fixtures();
        for thinking in ["", "已完成的推理"] {
            let blocks = serde_json::json!([
                {"type":"thinking", "thinking":thinking, "signature":"signed-reasoning"},
                {"type":"redacted_thinking", "data":"encrypted-reasoning"},
                {"type":"tool_use", "id":"c1", "name":"read", "input":{}}
            ]);
            let full: FullResponse = serde_json::from_value(serde_json::json!({
                "content":blocks, "stop_reason":"tool_use"
            }))
            .unwrap();
            let full = full.assemble(&provider.base_url, &model.id);
            let mut stream = Assembler::default();
            stream.issued_by(&provider.base_url, &model.id);
            let mut deltas = Vec::new();
            for event in [
                serde_json::json!({"type":"content_block_start", "index":0, "content_block":{"type":"thinking", "thinking":"", "signature":""}}),
                serde_json::json!({"type":"content_block_delta", "index":0, "delta":{"type":"thinking_delta", "thinking":thinking}}),
                serde_json::json!({"type":"content_block_delta", "index":0, "delta":{"type":"signature_delta", "signature":"signed-reasoning"}}),
                serde_json::json!({"type":"content_block_stop", "index":0}),
                serde_json::json!({"type":"content_block_start", "index":1, "content_block":blocks[1]}),
                serde_json::json!({"type":"content_block_stop", "index":1}),
                serde_json::json!({"type":"content_block_start", "index":2, "content_block":blocks[2]}),
                serde_json::json!({"type":"content_block_stop", "index":2}),
                serde_json::json!({"type":"message_delta", "delta":{"stop_reason":"tool_use"}}),
                serde_json::json!({"type":"message_stop"}),
            ] {
                stream.feed(serde_json::from_value(event).unwrap(), &mut |d| {
                    deltas.push(d)
                });
            }
            let streamed = stream.finish_stream();
            assert!(streamed.error.is_none());
            assert_eq!(streamed.message, full.message);
            assert!(!deltas.iter().any(|d| matches!(d, Delta::Notice(_))));
            let failed = streamed.clone().failed("stream interrupted");
            assert!(failed.tool_calls().is_empty());
            assert!(matches!(&failed.message, Message::Assistant { content, .. }
                if content.iter().all(|block| matches!(block, Block::Thinking { signature: None, .. }))));
            let stored: Message =
                serde_json::from_value(serde_json::to_value(streamed.message).unwrap()).unwrap();
            let messages = [
                Message::user_text("读一下文件"),
                stored,
                Message::Tool {
                    tool_call_id: "c1".into(),
                    name: "read".into(),
                    content: "文件内容".into(),
                    status: crate::llm::ToolStatus::Success,
                    images: Vec::new(),
                },
            ];
            let request = Request {
                model: &model,
                provider: &provider,
                messages: &messages,
                tools: &[],
                level: "high",
                session_id: "s",
                cache_hints: false,
            };
            let body = serde_json::to_value(build_request(&request)).unwrap();
            assert_eq!(body["messages"][1]["content"], blocks);
            let switched =
                serde_json::to_value(crate::llm::responses::build_request(&request, true)).unwrap();
            assert_eq!(switched["input"].as_array().unwrap().len(), 3);
            assert_eq!(switched["input"][1]["type"], "function_call");
            assert_eq!(switched["input"][2]["type"], "function_call_output");
        }
    }

    #[test]
    fn tool_results_are_grouped_into_one_user_message() {
        let (model, provider) = fixtures();
        let messages = vec![
            Message::Assistant {
                content: vec![
                    Block::ToolCall {
                        id: "a".into(),
                        name: "read".into(),
                        arguments: serde_json::json!({}),
                    },
                    Block::ToolCall {
                        id: "b".into(),
                        name: "read".into(),
                        arguments: serde_json::json!({}),
                    },
                ],
                stop_reason: Some(StopReason::ToolUse),
            },
            Message::Tool {
                status: crate::llm::ToolStatus::Success,
                images: Vec::new(),
                tool_call_id: "a".into(),
                name: "read".into(),
                content: "A".into(),
            },
            Message::Tool {
                status: crate::llm::ToolStatus::Error,
                images: Vec::new(),
                tool_call_id: "b".into(),
                name: "read".into(),
                content: "B".into(),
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
        let body = serde_json::to_value(build_request(&req)).unwrap();
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
        assert_eq!(body["messages"][1]["role"], "user");
        assert_eq!(body["messages"][1]["content"].as_array().unwrap().len(), 2);
        assert_eq!(body["messages"][1]["content"][0]["is_error"], false);
        assert_eq!(body["messages"][1]["content"][1]["is_error"], true);
        assert!(
            body["messages"][1]["content"][1]["content"]
                .as_str()
                .unwrap()
                .contains("失败")
        );
    }

    #[test]
    fn streaming_events_assemble_thinking_text_and_tool_use() {
        let mut assembler = Assembler::default();
        let mut text = String::new();
        let mut sink = |delta: Delta| match delta {
            Delta::Text(t) => text.push_str(&t),
            Delta::Thinking(_) | Delta::Notice(_) | Delta::Retry(_) => {}
        };
        let events = [
            (
                "message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":90}}}"#,
            ),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}"#,
            ),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"hi"}}"#,
            ),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"t1","name":"read"}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"a\"}"}}"#,
            ),
            (
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}"#,
            ),
        ];
        for (name, frame) in events {
            let event = parse_event(Some(name), frame).unwrap().unwrap();
            assembler.feed(event, &mut sink);
        }
        let completion = assembler.finish();
        assert_eq!(completion.text(), "hi");
        assert_eq!(completion.message.thinking(), "hmm");
        assert_eq!(completion.usage.input, 10);
        assert_eq!(completion.usage.cache_read, 90);
        assert_eq!(completion.usage.output, 7);
        assert_eq!(completion.stop_reason, StopReason::ToolUse);
        let calls = completion.tool_calls();
        assert_eq!(calls[0].2["path"], "a");
    }

    #[test]
    fn an_error_event_produces_an_error_completion() {
        let mut assembler = Assembler::default();
        let mut sink = |_: Delta| {};
        let event = parse_event(
            None,
            r#"{"type":"error","error":{"message":"prompt is too long"}}"#,
        )
        .unwrap()
        .unwrap();
        assembler.feed(event, &mut sink);
        let completion = assembler.finish();
        assert_eq!(completion.stop_reason, StopReason::Error);
        assert!(completion.error.unwrap().contains("too long"));
    }

    #[test]
    fn endpoint_handles_both_base_url_shapes() {
        assert_eq!(
            endpoint("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(endpoint("https://x/v1"), "https://x/v1/messages");
        assert_eq!(endpoint("https://x/v1/messages"), "https://x/v1/messages");
    }

    #[test]
    fn hosted_search_is_appended_after_the_function_tools_and_replayed() {
        let (mut model, provider) = fixtures();
        model.search = true;
        let messages = vec![Message::Assistant {
            content: vec![
                Block::Hosted {
                    provider: provider.base_url.clone(),
                    model: model.id.clone(),
                    payload: serde_json::json!({
                        "type": "server_tool_use",
                        "id": "srv_1",
                        "name": "web_search",
                        "input": {"query": "pi"}
                    }),
                },
                Block::Hosted {
                    provider: "https://elsewhere.example".into(),
                    model: "other".into(),
                    payload: serde_json::json!({"type": "server_tool_use", "id": "nope", "name": "web_search", "input": {}}),
                },
                Block::Text {
                    text: "answer".into(),
                },
            ],
            stop_reason: Some(StopReason::Pause),
        }];
        let spec = crate::llm::ToolSpec {
            name: "read".into(),
            description: "read".into(),
            parameters: serde_json::json!({"type": "object"}),
        };
        let tools = [spec];
        let req = Request {
            model: &model,
            provider: &provider,
            messages: &messages,
            tools: &tools,
            level: "high",
            session_id: "s",
            cache_hints: false,
        };
        let body = serde_json::to_value(build_request(&req)).unwrap();
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools[0]["name"], "read");
        assert!(tools[0].get("type").is_none());
        assert_eq!(tools[1]["type"], "web_search_20250305");
        assert_eq!(tools[1]["name"], "web_search");
        assert_eq!(tools[1]["max_uses"], 5);
        let blocks = &body["messages"][0]["content"];
        assert_eq!(blocks[0]["type"], "server_tool_use");
        assert_eq!(blocks[0]["id"], "srv_1");
        assert_eq!(blocks[1]["type"], "text");
        assert!(!body.to_string().contains("nope"));
    }

    #[test]
    fn a_paused_search_is_not_a_local_tool_call() {
        let (model, provider) = fixtures();
        let mut assembler = Assembler::default();
        assembler.issued_by(&provider.base_url, &model.id);
        let mut sink = |_: Delta| {};
        let events = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"srv_1","name":"web_search"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"pi\"}"}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","tool_use_id":"srv_1","content":[{"type":"web_search_result","url":"https://example.com","title":"docs","encrypted_content":"opaque-search-content"}]}}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"yes"}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"citations_delta","citation":{"type":"web_search_result_location","url":"https://example.com","title":"docs"}}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"pause_turn"}}"#,
        ];
        for frame in events {
            assembler.feed(parse_event(None, frame).unwrap().unwrap(), &mut sink);
        }
        let completion = assembler.finish();
        assert_eq!(completion.stop_reason, StopReason::Pause);
        assert!(completion.tool_calls().is_empty());
        let Message::Assistant { content, .. } = &completion.message else {
            panic!()
        };
        assert!(
            matches!(&content[0], Block::Hosted { payload, provider: origin, model: origin_model }
            if payload["id"] == "srv_1"
                && payload["input"]["query"] == "pi"
                && origin == &provider.base_url
                && origin_model == &model.id)
        );
        assert!(
            matches!(&content[1], Block::Hosted { payload, .. } if payload["type"] == "web_search_tool_result")
        );
        assert!(matches!(&content[2], Block::Text { text } if text == "yes"));
        assert!(matches!(&content[3], Block::Citation { url, .. } if url == "https://example.com"));
        let body = serde_json::to_value(build_request(&Request {
            model: &model,
            provider: &provider,
            messages: std::slice::from_ref(&completion.message),
            tools: &[],
            level: "high",
            session_id: "s",
            cache_hints: false,
        }))
        .unwrap();
        for (index, block) in content[..2].iter().enumerate() {
            let Block::Hosted { payload, .. } = block else {
                panic!()
            };
            assert_eq!(&body["messages"][0]["content"][index], payload);
        }
        assert_eq!(
            body["messages"][0]["content"][1]["content"][0]["encrypted_content"],
            "opaque-search-content"
        );
    }
    /// An Anthropic tool result accepts a block array, so the image rides inside the result.
    #[test]
    fn a_tool_result_with_an_image_becomes_content_blocks() {
        use crate::llm::ToolStatus;
        let (model, provider) = fixtures();
        let tool = Message::Tool {
            tool_call_id: "tu-1".into(),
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
        let body = serde_json::to_value(build_request(&req)).unwrap();
        let content = &body["messages"][0]["content"][0]["content"];
        assert_eq!(content[0]["type"], "text", "{body}");
        assert_eq!(content[1]["type"], "image", "{body}");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
        assert_eq!(content[1]["source"]["data"], "AAAA");

        // A text-only result keeps the plain string shape.
        let plain = Message::Tool {
            tool_call_id: "tu-2".into(),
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
        let body = serde_json::to_value(build_request(&req)).unwrap();
        assert!(
            body["messages"][0]["content"][0]["content"].is_string(),
            "{body}"
        );
    }
}
