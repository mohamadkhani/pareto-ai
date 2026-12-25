//! OpenAI SSE → Anthropic event sequence (D77).
//!
//! The adapter works on the already-forwarded bytes: text streams immediately,
//! tool-call arguments are buffered until the upstream's `finish_reason` so
//! the blocks can be emitted sequentially with stable indices, and the
//! terminal events wait for the final usage chunk. A silent stretch longer than
//! [`PING_GAP`] emits an SSE `ping`, because Claude Code aborts a response on
//! its idle timeout. There is no `[DONE]` terminator. A failure after the first
//! byte becomes one `event: error` and the stream ends without `message_stop`.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use axum::body::Body;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};

use super::error::{envelope, error_type_for_code};
use super::render::stop_reason as map_stop_reason;
use crate::upstream::sse::{MAX_LINE_BYTES, Usage, usage_from_json};

/// Everything the stream adapter needs from the request.
#[derive(Debug, Clone)]
pub struct StreamContext {
    /// The server request id; the message id is `msg_<request-ulid>`.
    pub request_id: String,
    /// The model string the client sent.
    pub model: String,
    /// The requested stop sequences.
    pub stop_sequences: Vec<String>,
    /// The reservation estimate reported in `message_start`.
    pub input_tokens: i64,
}

/// One buffered tool call, keyed by the upstream's tool index.
#[derive(Debug, Default)]
struct ToolAccum {
    id: String,
    name: String,
    arguments: String,
}

/// The incremental translator. Feed it upstream bytes with [`Translator::push`]
/// and close it with [`Translator::finish`]; both return the event frames to
/// forward, in order.
#[derive(Debug)]
pub struct Translator {
    ctx: StreamContext,
    started: bool,
    line: Vec<u8>,
    text_open: bool,
    text_index: usize,
    next_index: usize,
    /// The last `stop_tail_chars` characters of the answer. Only the tail is
    /// needed to detect a trailing stop sequence; keeping the whole answer
    /// would grow memory with output size on every stream.
    text_tail: String,
    /// Total answer characters, for the fallback output-token estimate.
    output_chars: usize,
    /// Longest requested stop sequence, in characters.
    stop_tail_chars: usize,
    tools: BTreeMap<i64, ToolAccum>,
    finish_reason: Option<String>,
    usage: Option<Usage>,
    errored: bool,
    finished: bool,
}

impl Translator {
    pub fn new(ctx: StreamContext) -> Self {
        let stop_tail_chars = ctx
            .stop_sequences
            .iter()
            .map(|sequence| sequence.chars().count())
            .max()
            .unwrap_or(0);
        Self {
            ctx,
            started: false,
            line: Vec::new(),
            text_open: false,
            text_index: 0,
            next_index: 0,
            text_tail: String::new(),
            output_chars: 0,
            stop_tail_chars,
            tools: BTreeMap::new(),
            finish_reason: None,
            usage: None,
            errored: false,
            finished: false,
        }
    }

    /// Whether the stream already emitted `event: error` (no terminal events
    /// may follow).
    pub fn errored(&self) -> bool {
        self.errored
    }

    /// Emits `message_start` once, with the reservation estimate and an empty
    /// content list.
    pub fn start(&mut self) -> Vec<Bytes> {
        if self.started {
            return Vec::new();
        }
        self.started = true;
        vec![event(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": format!("msg_{}", self.ctx.request_id),
                    "type": "message",
                    "role": "assistant",
                    "model": self.ctx.model,
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {
                        "input_tokens": self.ctx.input_tokens,
                        "output_tokens": 0,
                        "cache_creation_input_tokens": 0,
                        "cache_read_input_tokens": 0
                    }
                }
            }),
        )]
    }

    /// Consumes one upstream chunk and returns the frames it produced. Chunk
    /// boundaries are arbitrary; lines are buffered internally.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Bytes> {
        let mut out = Vec::new();
        if self.errored {
            return out;
        }
        self.line.extend_from_slice(bytes);
        while let Some(position) = self.line.iter().position(|byte| *byte == b'\n') {
            let mut line: Vec<u8> = self.line.drain(..=position).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.handle_line(&line, &mut out);
            if self.errored {
                return out;
            }
        }
        if self.line.len() > MAX_LINE_BYTES {
            self.fail_typed(
                "api_error",
                "the upstream stream line exceeded the size cap",
                &mut out,
            );
        }
        out
    }

    /// Emits the buffered tool blocks and the terminal events. A no-op after
    /// an error or a second call.
    pub fn finish(&mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        if self.finished {
            return out;
        }
        self.finished = true;
        if self.errored || !self.started {
            return out;
        }

        if self.text_open {
            out.push(event(
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": self.text_index }),
            ));
            self.text_open = false;
        }
        // The cached tool blocks are consumed below; their argument text still
        // counts toward the fallback output-token estimate.
        let tool_chars: usize = self
            .tools
            .values()
            .map(|tool| tool.arguments.chars().count())
            .sum();
        for (_, tool) in std::mem::take(&mut self.tools) {
            let tool_name = tool.name.clone();
            let index = self.take_index();
            let id = match tool.id.is_empty() {
                true => format!("toolu_{}_{index}", self.ctx.request_id),
                false => tool.id,
            };
            let name = match tool.name.is_empty() {
                true => "tool".to_string(),
                false => tool.name,
            };
            out.push(event(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": {
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": {}
                    }
                }),
            ));
            // The non-streaming path replaces invalid arguments with `{}`; the
            // stream must do the same, or the client's JSON parser fails on
            // the partial input it accumulates.
            let arguments = match serde_json::from_str::<Value>(&tool.arguments) {
                Ok(Value::Object(_)) => tool.arguments,
                _ if tool.arguments.is_empty() => String::new(),
                _ => {
                    tracing::warn!(
                        tool = tool_name.as_str(),
                        "the upstream tool arguments are not a JSON object; sending an empty input"
                    );
                    String::new()
                }
            };
            if !arguments.is_empty() {
                out.push(event(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": { "type": "input_json_delta", "partial_json": arguments }
                    }),
                ));
            }
            out.push(event(
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": index }),
            ));
        }

        let (stop_reason, stop_sequence) = map_stop_reason(
            self.finish_reason.as_deref(),
            &self.text_tail,
            &self.ctx.stop_sequences,
        );
        let input_tokens = self
            .usage
            .as_ref()
            .and_then(|usage| usage.input_tokens)
            .unwrap_or(self.ctx.input_tokens);
        let output_tokens = self
            .usage
            .as_ref()
            .and_then(|usage| usage.output_tokens)
            .unwrap_or(((self.output_chars + tool_chars) / 4) as i64);
        out.push(event(
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": stop_reason, "stop_sequence": stop_sequence },
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": output_tokens,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0
                }
            }),
        ));
        out.push(event("message_stop", json!({ "type": "message_stop" })));
        out
    }

    /// Emits one `event: error` (an upstream transport failure that reached
    /// the adapter instead of the pipeline's in-band error event) and stops.
    pub fn fail(&mut self, message: &str) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.fail_typed("api_error", message, &mut out);
        out
    }

    /// Handles one complete SSE line.
    fn handle_line(&mut self, line: &[u8], out: &mut Vec<Bytes>) {
        let Ok(text) = std::str::from_utf8(line) else {
            return;
        };
        let Some(payload) = text.strip_prefix("data:") else {
            return;
        };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(payload) else {
            self.fail_typed(
                "api_error",
                "the upstream stream sent a malformed chunk",
                out,
            );
            return;
        };
        if let Some(error) = value.get("error") {
            let code = error
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("upstream_error");
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the upstream stream failed");
            self.fail_typed(error_type_for_code(code), message, out);
            return;
        }
        self.handle_chunk(&value, out);
    }

    /// Consumes one parsed OpenAI chunk.
    fn handle_chunk(&mut self, value: &Value, out: &mut Vec<Bytes>) {
        if let Some(usage) = usage_from_json(value, None) {
            self.usage = Some(usage);
        }
        let Some(choice) = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            return;
        };
        if let Some(delta) = choice.get("delta").or_else(|| choice.get("message")) {
            if let Some(text) = delta.get("content").and_then(Value::as_str)
                && !text.is_empty()
            {
                self.push_text(text, out);
            }
            if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for (position, call) in tool_calls.iter().enumerate() {
                    self.accumulate_tool(position, call);
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_string());
        }
    }

    /// Opens the text block on the first delta and streams every delta.
    fn push_text(&mut self, text: &str, out: &mut Vec<Bytes>) {
        if !self.text_open {
            let index = self.take_index();
            self.text_index = index;
            self.text_open = true;
            out.push(event(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": { "type": "text", "text": "" }
                }),
            ));
        }
        self.output_chars += text.chars().count();
        if self.stop_tail_chars > 0 {
            self.text_tail.push_str(text);
            let excess = self
                .text_tail
                .chars()
                .count()
                .saturating_sub(self.stop_tail_chars);
            if excess > 0 {
                let cut = self
                    .text_tail
                    .char_indices()
                    .nth(excess)
                    .map(|(index, _)| index)
                    .unwrap_or(self.text_tail.len());
                self.text_tail.drain(..cut);
            }
        }
        out.push(event(
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": self.text_index,
                "delta": { "type": "text_delta", "text": text }
            }),
        ));
    }

    /// Accumulates one streamed tool-call fragment.
    fn accumulate_tool(&mut self, position: usize, call: &Value) {
        let index = call
            .get("index")
            .and_then(Value::as_i64)
            .unwrap_or(position as i64);
        let entry = self.tools.entry(index).or_default();
        if let Some(id) = call
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            && entry.id.is_empty()
        {
            entry.id = id.to_string();
        }
        if let Some(function) = call.get("function") {
            if let Some(name) = function.get("name").and_then(Value::as_str)
                && !name.is_empty()
                && !entry.name.ends_with(name)
            {
                entry.name.push_str(name);
            }
            if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                entry.arguments.push_str(arguments);
            }
        }
    }

    /// Emits one typed `event: error` and marks the stream finished.
    fn fail_typed(&mut self, error_type: &str, message: &str, out: &mut Vec<Bytes>) {
        if self.errored {
            return;
        }
        self.errored = true;
        self.finished = true;
        out.push(event("error", envelope(error_type, message)));
    }

    fn take_index(&mut self) -> usize {
        let index = self.next_index;
        self.next_index += 1;
        index
    }
}

/// Wraps an OpenAI SSE [`Body`] so it streams the Anthropic event sequence.
/// How long the translated stream stays silent before an SSE `ping`. Claude
/// Code aborts a response on its idle timeout, and an OpenAI upstream can be
/// silent during a reasoning pause; its own `: keep-alive` comments carry no
/// data and are not forwarded.
const PING_GAP: Duration = Duration::from_secs(15);

/// `message_start` is emitted before the first upstream chunk is pulled; the
/// terminal events wait for the body to end (the pipeline forwards the final
/// usage chunk before `[DONE]`).
pub fn adapt_body(body: Body, ctx: StreamContext) -> Body {
    adapt_body_with_gap(body, ctx, PING_GAP)
}

/// [`adapt_body`] with an explicit silence budget, so a test does not wait 15
/// seconds. A silent interval writes one `ping`; it never disturbs the block
/// indices or the terminal sequence.
pub(crate) fn adapt_body_with_gap(body: Body, ctx: StreamContext, gap: Duration) -> Body {
    let mut translator = Translator::new(ctx);
    let pending: VecDeque<Bytes> = translator.start().into();
    let inner = body.into_data_stream();
    let stream = futures_util::stream::unfold(
        (inner, translator, pending, false),
        move |(mut inner, mut translator, mut pending, mut done)| async move {
            loop {
                if let Some(next) = pending.pop_front() {
                    return Some((
                        Ok::<Bytes, std::convert::Infallible>(next),
                        (inner, translator, pending, done),
                    ));
                }
                if done {
                    return None;
                }
                match tokio::time::timeout(gap, inner.next()).await {
                    Err(_) => {
                        pending.push_back(event("ping", json!({ "type": "ping" })));
                    }
                    Ok(Some(Ok(chunk))) => {
                        pending.extend(translator.push(&chunk));
                        if translator.errored() {
                            done = true;
                        }
                    }
                    Ok(Some(Err(error))) => {
                        tracing::debug!(error = %error, "an Anthropic stream body failed");
                        pending.extend(translator.fail("the upstream stream failed"));
                        done = true;
                    }
                    Ok(None) => {
                        pending.extend(translator.finish());
                        done = true;
                    }
                }
            }
        },
    );
    Body::from_stream(stream)
}

/// One `event:` + `data:` frame.
fn event(name: &str, data: Value) -> Bytes {
    Bytes::from(format!("event: {name}\ndata: {data}\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(input_tokens: i64, stop_sequences: &[&str]) -> StreamContext {
        StreamContext {
            request_id: "req-1".to_string(),
            model: "claude-sonnet-4-5".to_string(),
            stop_sequences: stop_sequences
                .iter()
                .map(|sequence| (*sequence).to_string())
                .collect(),
            input_tokens,
        }
    }

    fn events(frames: &[Bytes]) -> Vec<(String, Value)> {
        frames
            .iter()
            .map(|frame| {
                let text = std::str::from_utf8(frame).expect("ASCII frame");
                let mut name = String::new();
                let mut data = Value::Null;
                for line in text.lines() {
                    if let Some(value) = line.strip_prefix("event: ") {
                        name = value.to_string();
                    } else if let Some(value) = line.strip_prefix("data: ") {
                        data = serde_json::from_str(value).expect("JSON data");
                    }
                }
                (name, data)
            })
            .collect()
    }

    fn names(events: &[(String, Value)]) -> Vec<&str> {
        events.iter().map(|(name, _)| name.as_str()).collect()
    }

    #[test]
    fn text_streams_immediately_and_terminal_events_wait_for_usage() {
        let mut translator = Translator::new(context(7, &[]));
        let mut out = translator.start();
        // A line split across two chunks must still parse once.
        out.extend(translator.push(b"data: {\"choices\":[{\"delta\":{\"content\":\"Hel"));
        out.extend(translator.push(
            b"lo\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        ));
        out.extend(translator.push(
            b"data: {\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n",
        ));
        out.extend(translator.finish());

        let events = events(&out);
        assert_eq!(
            names(&events),
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        assert_eq!(events[0].1["message"]["model"], "claude-sonnet-4-5");
        assert_eq!(events[0].1["message"]["content"], json!([]));
        assert_eq!(events[0].1["message"]["usage"]["input_tokens"], 7);
        assert_eq!(
            events[2].1["delta"],
            json!({"type": "text_delta", "text": "Hello"})
        );
        assert_eq!(events[4].1["delta"]["stop_reason"], "end_turn");
        assert_eq!(events[4].1["usage"]["input_tokens"], 5);
        assert_eq!(events[4].1["usage"]["output_tokens"], 2);
    }

    #[test]
    fn tool_arguments_are_buffered_and_follow_the_text_with_stable_indices() {
        let mut translator = Translator::new(context(3, &[]));
        let mut out = translator.start();
        for chunk in [
            r#"data: {"choices":[{"delta":{"content":"Let me check"}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"get_weather","arguments":"{\"city\":"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"Paris\"}"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            "data: [DONE]",
        ] {
            out.extend(translator.push(format!("{chunk}\n\n").as_bytes()));
        }
        out.extend(translator.finish());

        let events = events(&out);
        assert_eq!(
            names(&events),
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        assert_eq!(events[1].1["index"], 0);
        assert_eq!(events[4].1["index"], 1, "the tool block follows the text");
        assert_eq!(events[4].1["content_block"]["type"], "tool_use");
        assert_eq!(events[4].1["content_block"]["id"], "call_1");
        assert_eq!(events[4].1["content_block"]["input"], json!({}));
        assert_eq!(
            events[5].1["delta"],
            json!({"type": "input_json_delta", "partial_json": "{\"city\":\"Paris\"}"})
        );
        assert_eq!(events[7].1["delta"]["stop_reason"], "tool_use");
    }

    #[test]
    fn a_tool_only_answer_starts_at_index_zero() {
        let mut translator = Translator::new(context(1, &[]));
        let mut out = translator.start();
        out.extend(translator.push(
            br#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_9","function":{"name":"noop","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}

"#,
        ));
        out.extend(translator.finish());
        let events = events(&out);
        assert_eq!(events[1].0, "content_block_start");
        assert_eq!(events[1].1["index"], 0);
    }

    #[test]
    fn an_in_band_error_ends_the_stream_without_terminal_events() {
        let mut translator = Translator::new(context(1, &[]));
        let mut out = translator.start();
        out.extend(translator.push(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\ndata: {\"error\":{\"code\":\"upstream_stream_failed\",\"message\":\"boom\",\"request_id\":\"req-1\"}}\n\ndata: [DONE]\n\n",
        ));
        out.extend(translator.finish());
        let events = events(&out);
        assert_eq!(events.last().map(|(name, _)| name.as_str()), Some("error"));
        assert_eq!(
            events
                .last()
                .map(|(_, data)| data["error"]["type"].as_str()),
            Some(Some("api_error"))
        );
        assert!(
            names(&events).iter().all(|name| *name != "message_stop"),
            "no message_stop follows an error"
        );
        assert!(translator.errored());
    }

    #[test]
    fn an_invalid_request_code_maps_to_invalid_request_error() {
        let mut translator = Translator::new(context(1, &[]));
        let mut out = translator.start();
        out.extend(translator.push(
            b"data: {\"error\":{\"code\":\"invalid_request\",\"message\":\"bad\",\"request_id\":\"r\"}}\n\n",
        ));
        let events = events(&out);
        assert_eq!(events[1].1["error"]["type"], json!("invalid_request_error"));
    }

    #[test]
    fn a_stop_sequence_in_the_streamed_text_is_reported() {
        let mut translator = Translator::new(context(1, &["END"]));
        let mut out = translator.start();
        out.extend(translator.push(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"the END\"},\"finish_reason\":\"stop\"}]}\n\n",
        ));
        out.extend(translator.finish());
        let events = events(&out);
        let delta = events
            .iter()
            .find(|(name, _)| name == "message_delta")
            .map(|(_, data)| data)
            .expect("message_delta");
        assert_eq!(delta["delta"]["stop_reason"], "stop_sequence");
        assert_eq!(delta["delta"]["stop_sequence"], "END");
    }

    #[test]
    fn a_long_answer_keeps_only_the_stop_sequence_tail() {
        let mut translator = Translator::new(context(1, &["END"]));
        translator.start();
        let long = "x".repeat(10_000);
        translator.push(
            format!(
                "data: {}\n\n",
                json!({"choices": [{"delta": {"content": long}}]})
            )
            .as_bytes(),
        );
        assert!(
            translator.text_tail.chars().count() <= 3,
            "the retained tail is bounded by the longest stop sequence"
        );
        translator.push(
            format!(
                "data: {}\n\n",
                json!({"choices": [{"delta": {"content": "END"}, "finish_reason": "stop"}]})
            )
            .as_bytes(),
        );
        let events = events(&translator.finish());
        let delta = events
            .iter()
            .find(|(name, _)| name == "message_delta")
            .map(|(_, data)| data)
            .expect("message_delta");
        assert_eq!(delta["delta"]["stop_reason"], "stop_sequence");
        assert_eq!(delta["delta"]["stop_sequence"], "END");
    }

    #[test]
    fn invalid_streamed_tool_arguments_do_not_reach_the_client() {
        let mut translator = Translator::new(context(1, &[]));
        translator.start();
        translator.push(
            format!(
                "data: {}\n\n",
                json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1",
                       "function": {"name": "get_weather", "arguments": "not json"}}]}}]})
            )
            .as_bytes(),
        );
        translator.push(
            format!(
                "data: {}\n\n",
                json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})
            )
            .as_bytes(),
        );
        let events = events(&translator.finish());
        let names = names(&events);
        assert!(
            !names.contains(&"content_block_delta"),
            "no partial_json delta for invalid arguments: {names:?}"
        );
        let start = events
            .iter()
            .find(|(name, _)| name == "content_block_start")
            .map(|(_, data)| data)
            .expect("the tool block still starts");
        assert_eq!(start["content_block"]["input"], json!({}));
    }

    #[test]
    fn a_tool_only_answer_without_usage_reports_output_tokens() {
        let mut translator = Translator::new(context(1, &[]));
        translator.start();
        translator.push(
            format!(
                "data: {}\n\n",
                json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1",
                       "function": {"name": "get_weather",
                                    "arguments": "{\"city\":\"Paris\"}"}}]}}]})
            )
            .as_bytes(),
        );
        translator.push(
            format!(
                "data: {}\n\n",
                json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})
            )
            .as_bytes(),
        );
        let events = events(&translator.finish());
        let delta = events
            .iter()
            .find(|(name, _)| name == "message_delta")
            .map(|(_, data)| data)
            .expect("message_delta");
        assert!(
            delta["usage"]["output_tokens"].as_i64().unwrap_or(0) > 0,
            "tool arguments count toward the fallback estimate"
        );
    }

    #[tokio::test]
    async fn a_silent_upstream_emits_a_ping_before_the_first_delta() {
        let chunk = Bytes::from(format!(
            "data: {}\n\n",
            json!({"choices": [{"delta": {"content": "hi"}, "finish_reason": null}]})
        ));
        let upstream = Body::from_stream(futures_util::stream::once(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            Ok::<Bytes, std::convert::Infallible>(chunk)
        }));
        let body = adapt_body_with_gap(upstream, context(7, &[]), Duration::from_millis(5));
        let frames: Vec<Bytes> = body
            .into_data_stream()
            .filter_map(|frame| async move { frame.ok() })
            .collect()
            .await;

        let events = events(&frames);
        let names = names(&events);
        let ping = names
            .iter()
            .position(|name| *name == "ping")
            .expect("a ping");
        let text = names
            .iter()
            .position(|name| *name == "content_block_delta")
            .expect("the text delta");
        assert!(ping < text, "the ping precedes the first delta: {names:?}");
    }
}
