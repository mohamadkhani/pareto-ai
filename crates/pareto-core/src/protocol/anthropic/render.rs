//! Non-streaming OpenAI completion → Anthropic message object.

use serde_json::{Map, Value, json};

/// Everything the renderer needs from the client request.
#[derive(Debug, Clone)]
pub struct RenderContext {
    /// The server request id; the message id is `msg_<request-ulid>`.
    pub request_id: String,
    /// The model string the client sent (echoed back unchanged).
    pub model: String,
    /// The requested stop sequences, used to detect `stop_sequence`.
    pub stop_sequences: Vec<String>,
}

/// Why a completion could not be rendered. The pipeline already answered
/// `200`, so the host maps this to a `502 api_error`.
#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error("{0}")]
    Invalid(String),
}

/// Renders one buffered OpenAI completion as an Anthropic message object.
///
/// Failure mode: [`RenderError::Invalid`] when the body is not a completion
/// with a `choices[0].message`. A malformed tool-call argument list degrades
/// to `input: {}` and a warning, never the raw string.
pub fn render_message(raw: &[u8], ctx: &RenderContext) -> Result<Value, RenderError> {
    let root: Value = serde_json::from_slice(raw)
        .map_err(|_| RenderError::Invalid("the upstream response is not valid JSON".to_string()))?;
    let choice = root
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| {
            RenderError::Invalid("the upstream response carries no choice".to_string())
        })?;
    let message = choice.get("message").ok_or_else(|| {
        RenderError::Invalid("the upstream choice carries no message".to_string())
    })?;

    let mut content: Vec<Value> = Vec::new();
    let text = message_text(message);
    if !text.is_empty() {
        content.push(json!({ "type": "text", "text": text }));
    }
    if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (index, call) in tool_calls.iter().enumerate() {
            if let Some(block) = tool_use_block(call, index, &ctx.request_id) {
                content.push(block);
            }
        }
    }

    let finish_reason = choice.get("finish_reason").and_then(Value::as_str);
    let has_tool_use = content
        .iter()
        .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"));
    let (mut stop_reason, stop_sequence) = stop_reason(finish_reason, &text, &ctx.stop_sequences);
    if !has_tool_use && matches!(finish_reason, Some("tool_calls") | Some("function_call")) {
        // Every tool call was malformed and dropped. Reporting `tool_use`
        // would make the client wait for a block that is not there.
        stop_reason = Some("end_turn");
    }

    let usage = root.get("usage");
    let usage_field = |key: &str| {
        usage
            .and_then(|usage| usage.get(key))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };
    Ok(json!({
        "id": format!("msg_{}", ctx.request_id),
        "type": "message",
        "role": "assistant",
        "model": ctx.model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": stop_sequence,
        "usage": {
            "input_tokens": usage_field("prompt_tokens"),
            "output_tokens": usage_field("completion_tokens"),
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0
        }
    }))
}

/// The visible text of an OpenAI message (`content` string, or text parts).
fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

/// One OpenAI `tool_calls` entry → one `tool_use` block, or `None` for a
/// malformed entry (logged, never fatal).
fn tool_use_block(call: &Value, index: usize, request_id: &str) -> Option<Value> {
    let function = call.get("function")?;
    let name = function.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() {
        tracing::warn!(index, "an upstream tool call carried no function name");
        return None;
    }
    let id = call
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("toolu_{request_id}_{index}"));
    let arguments = function
        .get("arguments")
        .and_then(Value::as_str)
        .unwrap_or("{}");
    let input = match serde_json::from_str::<Value>(arguments) {
        Ok(Value::Object(object)) => Value::Object(object),
        _ => {
            tracing::warn!(
                tool = name,
                "the upstream tool arguments are not a JSON object; sending an empty input"
            );
            Value::Object(Map::new())
        }
    };
    Some(json!({
        "type": "tool_use",
        "id": id,
        "name": name,
        "input": input
    }))
}

/// Maps an OpenAI `finish_reason` to `(stop_reason, stop_sequence)`.
///
/// `stop` becomes `stop_sequence` when the text ends with one of the requested
/// sequences (the longest suffix wins), otherwise `end_turn`. A missing
/// reason is `null`.
pub fn stop_reason(
    finish_reason: Option<&str>,
    text: &str,
    stop_sequences: &[String],
) -> (Option<&'static str>, Option<String>) {
    match finish_reason {
        None => (None, None),
        Some("stop") => match trailing_stop_sequence(text, stop_sequences) {
            Some(sequence) => (Some("stop_sequence"), Some(sequence.to_string())),
            None => (Some("end_turn"), None),
        },
        Some("length") => (Some("max_tokens"), None),
        Some("tool_calls") | Some("function_call") => (Some("tool_use"), None),
        Some("content_filter") => (Some("refusal"), None),
        Some(_) => (Some("end_turn"), None),
    }
}

/// The longest requested stop sequence the text ends with, if any.
pub fn trailing_stop_sequence<'a>(text: &str, stop_sequences: &'a [String]) -> Option<&'a str> {
    stop_sequences
        .iter()
        .filter(|sequence| !sequence.is_empty() && text.ends_with(sequence.as_str()))
        .max_by_key(|sequence| sequence.len())
        .map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(stop_sequences: &[&str]) -> RenderContext {
        RenderContext {
            request_id: "req-1".to_string(),
            model: "claude-sonnet-4-5".to_string(),
            stop_sequences: stop_sequences
                .iter()
                .map(|sequence| (*sequence).to_string())
                .collect(),
        }
    }

    #[test]
    fn text_and_tool_calls_render_with_parsed_input_and_zeroed_cache_usage() {
        let raw = json!({
            "id": "cmpl-1",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "sure",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 11, "completion_tokens": 7}
        });
        let message = render_message(raw.to_string().as_bytes(), &context(&[])).expect("renders");
        assert_eq!(message["id"], "msg_req-1");
        assert_eq!(message["type"], "message");
        assert_eq!(message["role"], "assistant");
        assert_eq!(message["model"], "claude-sonnet-4-5");
        assert_eq!(message["stop_reason"], "tool_use");
        assert_eq!(message["stop_sequence"], Value::Null);
        assert_eq!(
            message["content"],
            json!([
                {"type": "text", "text": "sure"},
                {"type": "tool_use", "id": "call_1", "name": "get_weather",
                 "input": {"city": "Paris"}}
            ])
        );
        assert_eq!(message["usage"]["input_tokens"], 11);
        assert_eq!(message["usage"]["output_tokens"], 7);
        assert_eq!(message["usage"]["cache_creation_input_tokens"], 0);
        assert_eq!(message["usage"]["cache_read_input_tokens"], 0);
    }

    #[test]
    fn malformed_tool_arguments_become_an_empty_input() {
        let raw = json!({
            "choices": [{
                "message": {
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "function": {"name": "get_weather", "arguments": "not json"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let message = render_message(raw.to_string().as_bytes(), &context(&[])).expect("renders");
        assert_eq!(message["content"][0]["input"], json!({}));
    }

    #[test]
    fn a_dropped_tool_call_does_not_report_tool_use() {
        let raw = json!({
            "choices": [{
                "message": {
                    "content": "no call",
                    "tool_calls": [{
                        "id": "call_1",
                        "function": {"name": "", "arguments": "{}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let message = render_message(raw.to_string().as_bytes(), &context(&[])).expect("renders");
        assert_eq!(
            message["content"],
            json!([{"type": "text", "text": "no call"}])
        );
        assert_eq!(message["stop_reason"], "end_turn");
    }

    #[test]
    fn finish_reasons_and_stop_sequences_map_as_documented() {
        assert_eq!(stop_reason(None, "", &[]), (None, None));
        assert_eq!(
            stop_reason(
                Some("stop"),
                "all done\n\nHuman:",
                &["\n\nHuman:".to_string()]
            ),
            (Some("stop_sequence"), Some("\n\nHuman:".to_string()))
        );
        assert_eq!(
            stop_reason(Some("stop"), "all done", &["STOP".to_string()]),
            (Some("end_turn"), None)
        );
        assert_eq!(
            stop_reason(Some("length"), "", &[]),
            (Some("max_tokens"), None)
        );
        assert_eq!(
            stop_reason(Some("tool_calls"), "", &[]),
            (Some("tool_use"), None)
        );
        assert_eq!(
            stop_reason(Some("content_filter"), "", &[]),
            (Some("refusal"), None)
        );
    }

    #[test]
    fn the_longest_matching_stop_sequence_wins() {
        let sequences = ["END".to_string(), "THE END".to_string()];
        assert_eq!(
            trailing_stop_sequence("it is THE END", &sequences),
            Some("THE END")
        );
    }

    #[test]
    fn a_body_without_a_choice_is_an_error() {
        let raw = json!({"error": {"message": "boom"}});
        assert!(
            render_message(raw.to_string().as_bytes(), &context(&[])).is_err(),
            "a body with no choices cannot be rendered"
        );
    }
}
