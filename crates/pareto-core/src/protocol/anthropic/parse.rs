//! Anthropic request → internal OpenAI-shaped request translation.
//!
//! The translation is a pure function of the request bytes; a host test can
//! assert the exact body that reaches the chat pipeline without any HTTP or
//! database. Unknown top-level fields are ignored (the official SDKs add
//! parameters over time); unknown content blocks and server tools are
//! rejected, because dropping them would change the meaning of the
//! conversation (D77).

use serde_json::{Map, Value, json};

use crate::upstream::sse;

/// Separator used when several text blocks (or system blocks) collapse into
/// one string.
const TEXT_JOIN: &str = "\n\n";

/// Why an Anthropic request was refused. Every variant is a `400
/// invalid_request_error` on the Anthropic surface; the code rides in the
/// message text only when it adds information.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TranslateError {
    /// A malformed or missing field.
    #[error("{0}")]
    Invalid(String),
    /// A content block type the gateway cannot model.
    #[error("{0}")]
    UnsupportedContent(String),
    /// A server tool (`type`-bearing tools entry).
    #[error("{0}")]
    UnsupportedTool(String),
    /// Serialization of the translated request failed (never expected).
    #[error("{0}")]
    Internal(String),
}

impl TranslateError {
    /// The machine-readable code the caller may surface.
    pub fn code(&self) -> &'static str {
        match self {
            TranslateError::UnsupportedContent(_) => "unsupported_content",
            TranslateError::UnsupportedTool(_) => "unsupported_tool",
            TranslateError::Invalid(_) | TranslateError::Internal(_) => "invalid_request",
        }
    }
}

/// One translated request: the OpenAI-shaped body plus the metadata the
/// handler and the stream adapter need.
#[derive(Debug, Clone)]
pub struct Translation {
    /// The OpenAI-shaped request [`crate::chat::execute`] accepts.
    pub body: Value,
    /// The model string the client sent (the response's `model`).
    pub model: String,
    pub stream: bool,
    pub max_tokens: Option<i64>,
    /// The requested stop sequences, used to detect `stop_sequence`.
    pub stop_sequences: Vec<String>,
    /// `metadata.user_id`, used as a sticky-session hint only when the
    /// `x-session-id` header is absent.
    pub metadata_user_id: Option<String>,
}

impl Translation {
    /// The translated request as the bytes [`crate::chat::execute`] takes.
    ///
    /// Failure mode: [`TranslateError::Internal`] when serialization fails.
    pub fn body_bytes(&self) -> Result<Vec<u8>, TranslateError> {
        serde_json::to_vec(&self.body)
            .map_err(|e| TranslateError::Internal(format!("serializing the request failed: {e}")))
    }

    /// The pipeline's reservation estimate: message text over four. This is
    /// the same number [`crate::chat`] books at pre-flight, and it is what
    /// `message_start` reports.
    pub fn input_token_estimate(&self) -> i64 {
        (self.message_text_chars() / 4) as i64
    }

    /// The `count_tokens` number: message text, tool schemas, and image
    /// payload over four. It is an estimate, not a provider tokenizer.
    pub fn count_input_tokens(&self) -> i64 {
        ((self.message_text_chars() + self.tool_schema_chars() + self.image_payload_chars()) / 4)
            as i64
    }

    /// Message text characters: every message's `content` text (string or
    /// text parts), exactly as the chat pipeline counts them.
    fn message_text_chars(&self) -> usize {
        self.body
            .get("messages")
            .and_then(Value::as_array)
            .map(|messages| {
                messages
                    .iter()
                    .filter_map(|message| message.get("content"))
                    .map(sse::text_chars)
                    .sum()
            })
            .unwrap_or(0)
    }

    /// Serialized length of the forwarded tool schemas, if any.
    fn tool_schema_chars(&self) -> usize {
        self.body
            .get("tools")
            .map(|tools| {
                serde_json::to_string(tools)
                    .map(|raw| raw.chars().count())
                    .unwrap_or(0)
            })
            .unwrap_or(0)
    }

    /// Characters of every `image_url` URL (base64 data URIs included).
    fn image_payload_chars(&self) -> usize {
        self.body
            .get("messages")
            .and_then(Value::as_array)
            .map(|messages| {
                messages
                    .iter()
                    .filter_map(|message| message.get("content").and_then(Value::as_array))
                    .flatten()
                    .filter_map(|part| part.get("image_url"))
                    .filter_map(|image| image.get("url").and_then(Value::as_str))
                    .map(|url| url.chars().count())
                    .sum()
            })
            .unwrap_or(0)
    }
}

/// Parses an Anthropic Messages request into the internal OpenAI shape.
///
/// `max_tokens` is optional here; `/v1/messages` requires it (400 when
/// absent) while `/v1/messages/count_tokens` does not.
///
/// Failure mode: [`TranslateError`] — a malformed field, an unsupported
/// content block, or a server tool.
pub fn translate_request(raw: &[u8]) -> Result<Translation, TranslateError> {
    let root: Value = serde_json::from_slice(raw)
        .map_err(|_| TranslateError::Invalid("invalid request body".to_string()))?;
    let object = root.as_object().ok_or_else(|| {
        TranslateError::Invalid("the request body must be a JSON object".to_string())
    })?;

    let model = object
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| TranslateError::Invalid("`model` must be a non-empty string".to_string()))?;

    let max_tokens = match object.get("max_tokens") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_i64().filter(|max| *max > 0).ok_or_else(|| {
            TranslateError::Invalid("`max_tokens` must be a positive integer".to_string())
        })?),
    };

    let messages = object
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| TranslateError::Invalid("`messages` must be an array".to_string()))?;
    if messages.is_empty() {
        return Err(TranslateError::Invalid(
            "`messages` must not be empty".to_string(),
        ));
    }

    let stream = match object.get("stream") {
        None | Some(Value::Null) => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| TranslateError::Invalid("`stream` must be a boolean".to_string()))?,
    };
    let stop_sequences = stop_sequences(object.get("stop_sequences"))?;

    let mut openai_messages: Vec<Value> = Vec::with_capacity(messages.len() + 1);
    if let Some(system) = system_text(object.get("system"))? {
        openai_messages.push(json!({ "role": "system", "content": system }));
    }
    for message in messages {
        translate_message(message, &mut openai_messages)?;
    }

    let mut body = Map::new();
    body.insert("model".to_string(), Value::String(model.clone()));
    body.insert("messages".to_string(), Value::Array(openai_messages));
    body.insert("stream".to_string(), Value::Bool(stream));
    if let Some(max_tokens) = max_tokens {
        body.insert("max_tokens".to_string(), json!(max_tokens));
    }
    for field in ["temperature", "top_p"] {
        if let Some(value) = object.get(field).filter(|value| !value.is_null()) {
            body.insert(field.to_string(), value.clone());
        }
    }
    if !stop_sequences.is_empty() {
        body.insert("stop".to_string(), json!(stop_sequences));
    }
    if let Some(tools) = translate_tools(object.get("tools"))? {
        body.insert("tools".to_string(), tools);
    }
    if let Some(choice) = translate_tool_choice(object.get("tool_choice"))? {
        body.insert("tool_choice".to_string(), choice);
    }

    let metadata_user_id = object
        .get("metadata")
        .and_then(|metadata| metadata.get("user_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|user_id| !user_id.is_empty())
        .map(str::to_owned);

    Ok(Translation {
        body: Value::Object(body),
        model,
        stream,
        max_tokens,
        stop_sequences,
        metadata_user_id,
    })
}

/// One Anthropic message → one assistant message, or one or more user/tool
/// messages.
fn translate_message(message: &Value, out: &mut Vec<Value>) -> Result<(), TranslateError> {
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .ok_or_else(|| TranslateError::Invalid("each message needs a `role`".to_string()))?;
    let content = message
        .get("content")
        .ok_or_else(|| TranslateError::Invalid("each message needs `content`".to_string()))?;
    match role {
        "assistant" => out.push(assistant_message(content)?),
        "user" => user_messages(content, out)?,
        // Claude Code sends mid-conversation system messages; they keep their
        // place in the conversation.
        "system" => {
            if let Some(text) = system_text(Some(content))?
                && !text.is_empty()
            {
                out.push(json!({ "role": "system", "content": text }));
            }
        }
        other => {
            return Err(TranslateError::Invalid(format!(
                "message role {other:?} is not supported"
            )));
        }
    }
    Ok(())
}

/// An assistant message: text content plus buffered `tool_calls`.
fn assistant_message(content: &Value) -> Result<Value, TranslateError> {
    let (content, tool_calls) = match content {
        Value::String(text) => (Value::String(text.clone()), Vec::new()),
        Value::Array(blocks) => {
            let mut texts: Vec<String> = Vec::new();
            let mut tool_calls: Vec<Value> = Vec::new();
            for block in blocks {
                match block_type(block)? {
                    "text" => texts.push(text_of(block)?.to_string()),
                    "thinking" | "redacted_thinking" => {}
                    "tool_use" => tool_calls.push(tool_use_call(block)?),
                    other => {
                        return Err(TranslateError::UnsupportedContent(format!(
                            "content block type {other:?} is not supported in an assistant message"
                        )));
                    }
                }
            }
            let content = match texts.is_empty() {
                true => Value::Null,
                false => Value::String(texts.join(TEXT_JOIN)),
            };
            (content, tool_calls)
        }
        _ => {
            return Err(TranslateError::Invalid(
                "message `content` must be a string or an array".to_string(),
            ));
        }
    };
    let mut message = json!({ "role": "assistant", "content": content });
    if !tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(tool_calls);
    }
    Ok(message)
}

/// One `tool_use` block → one OpenAI `tool_calls` entry.
fn tool_use_call(block: &Value) -> Result<Value, TranslateError> {
    let id = block
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| TranslateError::Invalid("a tool_use block needs an `id`".to_string()))?;
    let name = block
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| TranslateError::Invalid("a tool_use block needs a `name`".to_string()))?;
    let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
    if !input.is_object() {
        return Err(TranslateError::Invalid(
            "a tool_use `input` must be a JSON object".to_string(),
        ));
    }
    Ok(json!({
        "id": id,
        "type": "function",
        "function": { "name": name, "arguments": input.to_string() }
    }))
}

/// A user message: `tool_result` blocks become tool-role messages (in order,
/// immediately after the assistant turn), everything else — including the
/// images a tool result carries — becomes the user message that follows them.
fn user_messages(content: &Value, out: &mut Vec<Value>) -> Result<(), TranslateError> {
    match content {
        Value::String(text) => out.push(json!({ "role": "user", "content": text })),
        Value::Array(blocks) => {
            let mut tool_messages: Vec<Value> = Vec::new();
            let mut hoisted: Vec<Value> = Vec::new();
            let mut parts: Vec<Value> = Vec::new();
            for block in blocks {
                match block_type(block)? {
                    "text" => parts.push(json!({ "type": "text", "text": text_of(block)? })),
                    "image" => parts.push(image_part(block)?),
                    "tool_result" => tool_result_message(block, &mut tool_messages, &mut hoisted)?,
                    "thinking" | "redacted_thinking" => {}
                    other => {
                        return Err(TranslateError::UnsupportedContent(format!(
                            "content block type {other:?} is not supported in a user message"
                        )));
                    }
                }
            }
            out.extend(tool_messages);
            hoisted.extend(parts);
            if let Some(content) = collapse_parts(hoisted) {
                out.push(json!({ "role": "user", "content": content }));
            }
        }
        _ => {
            return Err(TranslateError::Invalid(
                "message `content` must be a string or an array".to_string(),
            ));
        }
    }
    Ok(())
}

/// Collapses a content-part list: a single string when every part is text,
/// otherwise the ordered part array.
fn collapse_parts(parts: Vec<Value>) -> Option<Value> {
    if parts.is_empty() {
        return None;
    }
    if parts
        .iter()
        .all(|part| part.get("type").and_then(Value::as_str) == Some("text"))
    {
        let text = parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(TEXT_JOIN);
        return Some(Value::String(text));
    }
    Some(Value::Array(parts))
}

/// One `image` block → an `image_url` part.
fn image_part(block: &Value) -> Result<Value, TranslateError> {
    let source = block
        .get("source")
        .ok_or_else(|| TranslateError::Invalid("an image block needs a `source`".to_string()))?;
    match source.get("type").and_then(Value::as_str) {
        Some("base64") => {
            let media_type = source
                .get("media_type")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|media| !media.is_empty())
                .ok_or_else(|| {
                    TranslateError::Invalid(
                        "a base64 image source needs a `media_type`".to_string(),
                    )
                })?;
            let data = source
                .get("data")
                .and_then(Value::as_str)
                .filter(|data| !data.is_empty())
                .ok_or_else(|| {
                    TranslateError::Invalid("a base64 image source needs `data`".to_string())
                })?;
            Ok(json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{media_type};base64,{data}") }
            }))
        }
        Some("url") => {
            let url = source
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .ok_or_else(|| {
                    TranslateError::Invalid("a url image source needs `url`".to_string())
                })?;
            Ok(json!({ "type": "image_url", "image_url": { "url": url } }))
        }
        _ => Err(TranslateError::UnsupportedContent(
            "an image source must be base64 or url".to_string(),
        )),
    }
}

/// One `tool_result` block → one OpenAI tool-role message, plus the images it
/// carries. The tool message holds text only, so each image is pushed to
/// `hoisted` for the user message that follows the tool results; documents and
/// any other block type are rejected, because the internal shape has no place
/// for them.
fn tool_result_message(
    block: &Value,
    tool_messages: &mut Vec<Value>,
    hoisted: &mut Vec<Value>,
) -> Result<(), TranslateError> {
    let tool_use_id = block
        .get("tool_use_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            TranslateError::Invalid("a tool_result block needs a `tool_use_id`".to_string())
        })?;
    let content = match block.get("content") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => {
            let mut texts: Vec<&str> = Vec::new();
            for part in blocks {
                match part.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        texts.push(part.get("text").and_then(Value::as_str).unwrap_or(""))
                    }
                    Some("image") => hoisted.push(image_part(part)?),
                    _ => {
                        return Err(TranslateError::UnsupportedContent(
                            "only text and image content is accepted inside a tool_result"
                                .to_string(),
                        ));
                    }
                }
            }
            texts.join(TEXT_JOIN)
        }
        Some(_) => {
            return Err(TranslateError::Invalid(
                "tool_result `content` must be a string or an array of text and image blocks"
                    .to_string(),
            ));
        }
    };
    tool_messages.push(json!({
        "role": "tool",
        "tool_call_id": tool_use_id,
        "content": content
    }));
    Ok(())
}

/// The system prompt: a string, or text blocks joined with [`TEXT_JOIN`].
fn system_text(system: Option<&Value>) -> Result<Option<String>, TranslateError> {
    match system {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.is_empty() => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(Value::Array(blocks)) => {
            let mut texts: Vec<&str> = Vec::new();
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => texts.push(text_of(block)?),
                    _ => {
                        return Err(TranslateError::UnsupportedContent(
                            "only text blocks are accepted in `system`".to_string(),
                        ));
                    }
                }
            }
            match texts.is_empty() {
                true => Ok(None),
                false => Ok(Some(texts.join(TEXT_JOIN))),
            }
        }
        Some(_) => Err(TranslateError::Invalid(
            "`system` must be a string or an array of text blocks".to_string(),
        )),
    }
}

/// The requested stop sequences.
fn stop_sequences(value: Option<&Value>) -> Result<Vec<String>, TranslateError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let array = value.as_array().ok_or_else(|| {
        TranslateError::Invalid("`stop_sequences` must be an array of strings".to_string())
    })?;
    array
        .iter()
        .map(|item| {
            item.as_str().map(str::to_owned).ok_or_else(|| {
                TranslateError::Invalid("`stop_sequences` must be an array of strings".to_string())
            })
        })
        .collect()
}

/// Client tools → OpenAI function tools. A `type` of `"custom"` is the
/// user-defined tool marker the API accepts; any other `type` names a server
/// tool and is rejected.
fn translate_tools(tools: Option<&Value>) -> Result<Option<Value>, TranslateError> {
    let Some(tools) = tools else {
        return Ok(None);
    };
    if tools.is_null() {
        return Ok(None);
    }
    let array = tools
        .as_array()
        .ok_or_else(|| TranslateError::Invalid("`tools` must be an array".to_string()))?;
    let mut out = Vec::with_capacity(array.len());
    for entry in array {
        if !entry.is_object() {
            return Err(TranslateError::Invalid(
                "each tool must be an object".to_string(),
            ));
        }
        if let Some(kind) = entry.get("type").and_then(Value::as_str)
            && kind != "custom"
        {
            return Err(TranslateError::UnsupportedTool(format!(
                "server tool {kind:?} is not supported"
            )));
        }
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| TranslateError::Invalid("each tool needs a `name`".to_string()))?;
        let description = entry
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let parameters = match entry.get("input_schema") {
            None | Some(Value::Null) => json!({ "type": "object" }),
            Some(schema) if schema.is_object() => schema.clone(),
            Some(_) => {
                return Err(TranslateError::Invalid(
                    "a tool's `input_schema` must be an object".to_string(),
                ));
            }
        };
        out.push(json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": parameters
            }
        }));
    }
    Ok(Some(Value::Array(out)))
}

/// `tool_choice` → the OpenAI value. Unknown kinds are rejected.
fn translate_tool_choice(value: Option<&Value>) -> Result<Option<Value>, TranslateError> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let kind = value.get("type").and_then(Value::as_str).ok_or_else(|| {
        TranslateError::Invalid("`tool_choice` must be an object with a `type`".to_string())
    })?;
    match kind {
        "auto" => Ok(Some(json!("auto"))),
        "any" => Ok(Some(json!("required"))),
        "none" => Ok(Some(json!("none"))),
        "tool" => {
            let name = value
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| {
                    TranslateError::Invalid(
                        "a tool_choice of type \"tool\" needs a `name`".to_string(),
                    )
                })?;
            Ok(Some(json!({
                "type": "function",
                "function": { "name": name }
            })))
        }
        other => Err(TranslateError::Invalid(format!(
            "tool_choice type {other:?} is not supported"
        ))),
    }
}

/// The `type` of one content block.
fn block_type(block: &Value) -> Result<&str, TranslateError> {
    block
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| TranslateError::Invalid("each content block needs a `type`".to_string()))
}

/// The `text` of a text block.
fn text_of(block: &Value) -> Result<&str, TranslateError> {
    block
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| TranslateError::Invalid("a text block needs `text`".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(value: Value) -> Translation {
        translate_request(value.to_string().as_bytes()).expect("the request translates")
    }

    #[test]
    fn a_full_request_translates_to_the_openai_shape() {
        let translation = parse(json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 1024,
            "system": [
                {"type": "text", "text": "be brief", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "and kind"}
            ],
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "what is this?"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAA"}}
                ]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "hmm"},
                    {"type": "text", "text": "let me check"},
                    {"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {"city": "Paris"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1",
                     "content": [{"type": "text", "text": "sunny"}, {"type": "text", "text": "21C"}]},
                    {"type": "text", "text": "thanks"}
                ]}
            ],
            "tools": [{"name": "get_weather", "description": "weather",
                       "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}}],
            "tool_choice": {"type": "any"},
            "temperature": 0.7,
            "top_p": 0.9,
            "top_k": 40,
            "stop_sequences": ["\n\nHuman:"],
            "stream": true,
            "metadata": {"user_id": "user-1"},
            "service_tier": "auto"
        }));

        assert_eq!(
            translation.body,
            json!({
                "model": "claude-sonnet-4-5",
                "messages": [
                    {"role": "system", "content": "be brief\n\nand kind"},
                    {"role": "user", "content": [
                        {"type": "text", "text": "what is this?"},
                        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}}
                    ]},
                    {"role": "assistant", "content": "let me check", "tool_calls": [
                        {"id": "toolu_1", "type": "function",
                         "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}
                    ]},
                    {"role": "tool", "tool_call_id": "toolu_1", "content": "sunny\n\n21C"},
                    {"role": "user", "content": "thanks"}
                ],
                "stream": true,
                "max_tokens": 1024,
                "temperature": 0.7,
                "top_p": 0.9,
                "stop": ["\n\nHuman:"],
                "tools": [{"type": "function", "function": {
                    "name": "get_weather", "description": "weather",
                    "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
                }}],
                "tool_choice": "required"
            })
        );
        assert_eq!(translation.model, "claude-sonnet-4-5");
        assert!(translation.stream);
        assert_eq!(translation.max_tokens, Some(1024));
        assert_eq!(translation.metadata_user_id.as_deref(), Some("user-1"));
        assert!(translation.input_token_estimate() > 0);
        assert!(
            translation.count_input_tokens() > translation.input_token_estimate(),
            "tool schemas and image payloads add to count_tokens"
        );
    }

    #[test]
    fn images_inside_tool_results_move_into_the_following_user_message() {
        let translation = parse(json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "a.png"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                        {"type": "text", "text": "the image"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAA"}}
                    ]},
                    {"type": "text", "text": "what is it?"}
                ]}
            ]
        }));
        assert_eq!(
            translation.body["messages"],
            json!([
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "toolu_1", "type": "function",
                     "function": {"name": "read", "arguments": "{\"path\":\"a.png\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "toolu_1", "content": "the image"},
                {"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}},
                    {"type": "text", "text": "what is it?"}
                ]}
            ])
        );
    }

    #[test]
    fn an_image_only_tool_result_keeps_an_empty_tool_message() {
        let translation = parse(json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t", "name": "read", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t", "content": [
                        {"type": "image", "source": {"type": "url", "url": "https://example.test/a.png"}}
                    ]}
                ]}
            ]
        }));
        assert_eq!(
            translation.body["messages"],
            json!([
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "t", "type": "function",
                     "function": {"name": "read", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "t", "content": ""},
                {"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": "https://example.test/a.png"}}
                ]}
            ])
        );
    }

    #[test]
    fn several_tool_results_keep_their_image_order() {
        let translation = parse(json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "read", "input": {"path": "a.png"}},
                    {"type": "tool_use", "id": "t2", "name": "read", "input": {"path": "b.png"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": [
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAA"}}
                    ]},
                    {"type": "tool_result", "tool_use_id": "t2", "content": [
                        {"type": "text", "text": "b"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "BBB"}}
                    ]},
                    {"type": "text", "text": "compare them"}
                ]}
            ]
        }));
        assert_eq!(
            translation.body["messages"],
            json!([
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "t1", "type": "function",
                     "function": {"name": "read", "arguments": "{\"path\":\"a.png\"}"}},
                    {"id": "t2", "type": "function",
                     "function": {"name": "read", "arguments": "{\"path\":\"b.png\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "t1", "content": ""},
                {"role": "tool", "tool_call_id": "t2", "content": "b"},
                {"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,BBB"}},
                    {"type": "text", "text": "compare them"}
                ]}
            ])
        );
    }

    #[test]
    fn url_images_string_content_and_auto_tool_choice_translate() {
        let translation = parse(json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": [
                    {"type": "image", "source": {"type": "url", "url": "https://example.test/a.png"}}
                ]},
                {"role": "assistant", "content": "hi"}
            ],
            "tools": [{"name": "noop"}],
            "tool_choice": {"type": "auto"}
        }));
        assert_eq!(
            translation.body["messages"],
            json!([
                {"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": "https://example.test/a.png"}}
                ]},
                {"role": "assistant", "content": "hi"}
            ])
        );
        assert_eq!(translation.body["tool_choice"], "auto");
        assert_eq!(translation.max_tokens, None);
        assert!(!translation.stream);
        assert!(translation.body.get("stream_options").is_none());
    }

    #[test]
    fn unknown_top_level_fields_are_ignored() {
        let translation = parse(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "thinking": {"type": "enabled", "budget_tokens": 1024},
            "cache_control": {"type": "ephemeral"},
            "output_config": {"effort": "high"}
        }));
        assert_eq!(
            translation.body,
            json!({
                "model": "m",
                "messages": [{"role": "user", "content": "hi"}],
                "stream": false
            })
        );
    }

    #[test]
    fn a_mid_conversation_system_message_keeps_its_place() {
        let translation = parse(json!({
            "model": "m",
            "max_tokens": 128,
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "system", "content": [{"type": "text", "text": "stay on topic"}]},
                {"role": "user", "content": "again"}
            ]
        }));
        assert_eq!(
            translation.body["messages"],
            json!([
                {"role": "user", "content": "hi"},
                {"role": "system", "content": "stay on topic"},
                {"role": "user", "content": "again"}
            ])
        );
    }

    #[test]
    fn a_custom_tool_marker_is_accepted() {
        let translation = parse(json!({
            "model": "m",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "custom", "name": "get_weather", "description": "weather",
                       "input_schema": {"type": "object"}}]
        }));
        assert_eq!(
            translation.body["tools"][0]["function"]["name"],
            "get_weather"
        );
    }

    #[test]
    fn unsupported_blocks_and_server_tools_are_rejected_with_their_codes() {
        let document = translate_request(
            json!({
                "model": "m",
                "messages": [{"role": "user", "content": [
                    {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "AA"}}
                ]}]
            })
            .to_string()
            .as_bytes(),
        )
        .expect_err("documents are not modeled");
        assert_eq!(document.code(), "unsupported_content");

        let server_tool = translate_request(
            json!({
                "model": "m",
                "messages": [{"role": "user", "content": "hi"}],
                "tools": [{"type": "web_search_20250305", "name": "web_search"}]
            })
            .to_string()
            .as_bytes(),
        )
        .expect_err("server tools are rejected");
        assert_eq!(server_tool.code(), "unsupported_tool");

        let document_result = translate_request(
            json!({
                "model": "m",
                "messages": [{"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t", "content": [
                        {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "AA"}}
                    ]}
                ]}]
            })
            .to_string()
            .as_bytes(),
        )
        .expect_err("a document inside tool_result is rejected");
        assert_eq!(document_result.code(), "unsupported_content");
    }

    #[test]
    fn max_tokens_is_optional_but_must_be_positive_when_present() {
        let error = translate_request(
            json!({"model": "m", "messages": [{"role": "user", "content": "hi"}], "max_tokens": 0})
                .to_string()
                .as_bytes(),
        )
        .expect_err("zero is invalid");
        assert_eq!(error.code(), "invalid_request");

        let missing_model = translate_request(
            json!({"messages": [{"role": "user", "content": "hi"}]})
                .to_string()
                .as_bytes(),
        )
        .expect_err("model is required");
        assert_eq!(missing_model.code(), "invalid_request");
    }
}
