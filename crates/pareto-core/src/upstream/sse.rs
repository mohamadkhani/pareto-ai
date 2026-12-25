//! SSE inspection for the upstream chat stream.
//!
//! The stream is forwarded to the client as received, except that frames
//! marked by a provider's `reported_cost` `strip_paths` are consumed by the
//! gateway and withheld from the forwarded bytes (D88). This module *watches*
//! every line: it extracts the `usage` object from the final chunk (input, output,
//! cache, and reasoning tokens), extracts the reported cost from a provider's
//! configured `reported_cost` paths (D88), notices `[DONE]`, and flags protocol errors
//! (a `data:` payload that is not JSON, or an upstream `error` event) and
//! truncation (stream end without `[DONE]`). It also counts output **content
//! characters** so the estimation fallback (`chars/4`) has something to work
//! with: only `choices[].message.content` / `choices[].delta.content` (plus
//! `reasoning` when present) is counted — never JSON scaffolding or raw body
//! bytes (review M1).
//!
//! Known limitation: SSE events built from several `data:` lines (one JSON
//! payload continued across lines) are not reassembled; each `data:` line is
//! inspected as its own payload, so such an event is flagged `protocol_error`.
//! Forwarding is unaffected — the bytes reach the client untouched either way.
//!
//! The line buffer is capped at [`MAX_LINE_BYTES`]: a single huge line (or a
//! stream with no `\n` at all, e.g. CR-only line endings) can otherwise
//! accumulate without bound per request (review M2). Overflow sets
//! [`SseInspector::overflowed`]; the caller must end the stream with an
//! in-band `upstream_stream_failed` error and never fail over.

use serde_json::Value;

use crate::reported_cost::CompiledReportedCost;
use crate::upstream::detail::ProviderError;

/// Token counts as reported by an OpenAI-compatible `usage` object. Fields the
/// upstream omits stay `None` and are stored as NULL — never as 0. A negative
/// count is garbage from a broken upstream and is clamped to `0` at parse
/// time (review M2) so no downstream arithmetic can ever *credit* a budget.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub reasoning_tokens: Option<i64>,
    /// The provider's own cost for the request in USD, when it reports one
    /// (OpenRouter's `usage.cost`, D79). Observational only: it never replaces
    /// the cost computed from the offering's price row. Absent, negative or
    /// non-finite stays `None`.
    pub reported_cost_usd: Option<f64>,
}

/// One non-negative token count from the `usage` object: missing or negative
/// values become `Some(0)` / `None` — never a negative (review M2).
fn non_negative_int(value: &serde_json::Value, key: &str) -> Option<i64> {
    value
        .get(key)
        .and_then(serde_json::Value::as_i64)
        .map(|count| count.max(0))
}

/// One non-negative, finite dollar amount from the `usage` object. A negative
/// or non-finite value is garbage (it could only credit the operator) and
/// becomes `None`; a JSON string is not a number and also stays `None`.
fn non_negative_amount(value: &serde_json::Value, key: &str) -> Option<f64> {
    value
        .get(key)
        .and_then(serde_json::Value::as_f64)
        .filter(|amount| amount.is_finite() && *amount >= 0.0)
}

/// Extracts `usage` from a chunk object or a non-streaming response body.
/// `None` when the object carries no (or a null) `usage`. Every component is
/// clamped to be non-negative (review M2): `prompt_tokens: -5000000` books 0,
/// never a credit.
///
/// With a provider mapping (`reported_cost`, D88) a payload carrying no
/// `usage` object still yields a cost-only [`Usage`] from the configured
/// paths; when the payload does carry `usage`, the configured paths take
/// precedence over the built-in `usage.cost` / `usage.cost_usd` fallback.
pub fn usage_from_json(
    value: &serde_json::Value,
    reported: Option<&CompiledReportedCost>,
) -> Option<Usage> {
    let configured_cost = reported.and_then(|mapping| {
        (!mapping.paths.is_empty())
            .then(|| mapping.paths.extract(value))
            .flatten()
    });
    let Some(usage) = value.get("usage") else {
        return configured_cost.map(|reported_cost_usd| Usage {
            reported_cost_usd: Some(reported_cost_usd),
            ..Usage::default()
        });
    };
    if !usage.is_object() {
        return None;
    }
    let int = |key: &str| non_negative_int(usage, key);
    let details_int = |section: &str, keys: &[&str]| {
        let details = usage.get(section)?;
        keys.iter().find_map(|key| non_negative_int(details, key))
    };
    Some(Usage {
        input_tokens: int("prompt_tokens"),
        output_tokens: int("completion_tokens"),
        cache_read_tokens: details_int("prompt_tokens_details", &["cached_tokens"]),
        cache_write_tokens: details_int(
            "prompt_tokens_details",
            &["cache_creation_tokens", "cache_creation_input_tokens"],
        ),
        reasoning_tokens: details_int("completion_tokens_details", &["reasoning_tokens"]),
        // OpenRouter reports `usage.cost`; a compatible upstream such as
        // martllm reports the same amount as `usage.cost_usd` (D82). A
        // configured provider mapping (D88) wins over both.
        reported_cost_usd: configured_cost.or_else(|| {
            non_negative_amount(usage, "cost").or_else(|| non_negative_amount(usage, "cost_usd"))
        }),
    })
}

/// Characters of one JSON string or text-part array (multimodal content).
/// Shared with the input estimator in [`crate::chat`].
pub fn text_chars(value: &Value) -> usize {
    match value {
        Value::String(text) => text.chars().count(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text"))
            .map(text_chars)
            .sum(),
        _ => 0,
    }
}

/// Content characters of one completion chunk: `choices[].message.content` /
/// `choices[].delta.content`, plus `reasoning` when present. JSON scaffolding
/// and every other field count for nothing.
pub fn content_chars(payload: &Value) -> usize {
    let Some(choices) = payload.get("choices").and_then(Value::as_array) else {
        return 0;
    };
    let field = |container: &Value, key: &str| container.get(key).map(text_chars).unwrap_or(0);
    choices
        .iter()
        .filter_map(|choice| choice.get("message").or_else(|| choice.get("delta")))
        .map(|container| field(container, "content") + field(container, "reasoning"))
        .sum()
}

/// The largest incomplete `data:` line kept between chunks; see the module
/// docs (review M2).
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Incremental SSE parser: feed it the upstream bytes through
/// [`Self::forward`], which returns the bytes to send to the client and
/// records what was seen in the public fields.
///
/// Streams are forwarded exactly as received, with one exception a provider
/// can ask for through its reported-cost mapping (D88): frames marked by
/// `strip_paths` are consumed by the gateway. Such a frame's payload is still
/// inspected (the cost path may live there), but the `data:` line is withheld
/// from the forwarded bytes. An SSE event whose first line opens a withheld
/// frame is dropped whole, separator included, so a client never receives a
/// broken frame; if another line of the same event was already forwarded, only
/// the withheld line is dropped and the next separator still ends the event.
///
/// Line buffering is internal, so a `data:` line split across two chunks is
/// parsed once, not twice.
#[derive(Debug, Default)]
pub struct SseInspector {
    /// The current, incomplete line: its short `data:` prefix, then the
    /// payload once it has become long enough to hold back.
    head: Vec<u8>,
    /// The payload of the current line once held back; together with `head`
    /// it is the whole line so far.
    held: Vec<u8>,
    /// Whether the first line of the current event has been decided (a later
    /// line may not open a withheld event).
    event_seen: bool,
    /// An oversized withheld line is being skipped up to its newline.
    skipping_line: bool,
    /// The current event is withheld; its separator is dropped too.
    event_withheld: bool,
    mapping: Option<CompiledReportedCost>,
    /// Last `usage` seen in a `data:` payload (the final chunk's wins).
    pub usage: Option<Usage>,
    /// `[DONE]` was received: the stream ended cleanly.
    pub saw_done: bool,
    /// A `data:` payload was not JSON, or carried a non-null `error`.
    pub protocol_error: bool,
    /// The provider's own error object from the last error payload (D49):
    /// its code and message, redacted by the caller with the stream's
    /// [`crate::upstream::detail::Redactor`] before storage.
    pub provider_error: Option<ProviderError>,
    /// The line buffer overflowed [`MAX_LINE_BYTES`]; the stream is doomed and
    /// nothing else is inspected.
    pub overflowed: bool,
    /// Content characters of `data:` payloads that reach the client (excluding
    /// `[DONE]` and withheld frames), for the token estimation fallback —
    /// never scaffolding, never bytes.
    pub output_chars: usize,
}

/// The `data:` prefix with its optional single space; a line is held back
/// only once it reaches this far and the payload cannot parse yet.
const DATA_PREFIX: &[u8] = b"data: ";

/// What the inspector decided for one line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// Forward the line.
    Keep,
    /// Drop this line; it opens an event that is dropped whole.
    StripEvent,
    /// Drop this line only.
    StripLine,
}

impl SseInspector {
    pub fn new() -> Self {
        Self::default()
    }

    /// An inspector for a provider with the given reported-cost mapping; the
    /// mapping's strip paths withhold gateway-only frames from the forwarded
    /// bytes and its cost paths read the amount from any payload.
    pub fn with_mapping(mapping: Option<CompiledReportedCost>) -> Self {
        Self {
            mapping,
            ..Self::default()
        }
    }

    /// Feeds the next upstream chunk and returns the bytes to forward to the
    /// client. Complete lines are forwarded as soon as they are decided. A
    /// `data:` line that starts with `{` is held back only while its payload
    /// is both incomplete and could still turn out to be a frame to withhold
    /// (a JSON value is never a strict prefix of another, so the parse itself
    /// says whether more is coming). This holding happens only for a provider
    /// with strip paths; a line larger than [`MAX_LINE_BYTES`] overflows the
    /// stream. Nothing is forwarded once [`Self::overflowed`] is set.
    pub fn forward(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        for &byte in bytes {
            if self.overflowed {
                break;
            }
            if byte == b'\n' {
                if self.skipping_line {
                    self.skipping_line = false;
                    self.head.clear();
                    self.held.clear();
                    continue;
                }
                self.finish_line(&mut out, byte);
                continue;
            }
            if self.skipping_line {
                continue;
            }
            if self.held.is_empty() {
                self.head.push(byte);
                if self.head.len() >= HELD_LINE_BYTES && self.holds_payloads() {
                    self.maybe_hold();
                }
                if self.head.len() > MAX_LINE_BYTES {
                    self.overflow();
                }
                continue;
            }
            self.held.push(byte);
            if self.held.len() > MAX_LINE_BYTES {
                self.overflow();
            }
        }
        out
    }

    /// Whether a `data:` line's JSON payload is held back until its verdict is
    /// known (only a provider with strip paths can withhold a frame).
    fn holds_payloads(&self) -> bool {
        self.mapping
            .as_ref()
            .is_some_and(|mapping| mapping.strip.is_some())
    }

    /// Moves the current line from `head` to `held` when it is a `data:`
    /// line whose JSON payload is still incomplete (it may become a frame to
    /// withhold). Nothing of the line has been forwarded yet.
    fn maybe_hold(&mut self) {
        if self.head.starts_with(DATA_PREFIX) && payload_incomplete(&self.head[DATA_PREFIX.len()..])
        {
            self.held = std::mem::take(&mut self.head);
        }
    }

    /// Ends the current line: decides it, inspects its payload, and appends
    /// what should reach the client (terminator included) to `out`.
    fn finish_line(&mut self, out: &mut Vec<u8>, newline: u8) {
        let mut line = std::mem::take(&mut self.head);
        line.append(&mut self.held);
        match self.decide_line(&line) {
            Verdict::Keep => {
                out.extend_from_slice(&line);
                out.push(newline);
            }
            Verdict::StripEvent => self.event_withheld = true,
            Verdict::StripLine => {}
        }
    }

    /// Decides a complete line (without its `\n`) and inspects its payload.
    fn decide_line(&mut self, line: &[u8]) -> Verdict {
        let mut content = line;
        if content.last() == Some(&b'\r') {
            content = &content[..content.len() - 1];
        }
        if content.is_empty() {
            // Event separator: the next event starts fresh. A separator that
            // closes a withheld event is dropped with it.
            self.event_seen = false;
            return match std::mem::take(&mut self.event_withheld) {
                true => Verdict::StripLine,
                false => Verdict::Keep,
            };
        }
        let first_of_event = !self.event_seen;
        self.event_seen = true;
        // SSE comments (`: keep-alive`) and fields other than `data` carry no
        // payload.
        if content[0] == b':' {
            return Verdict::Keep;
        }
        let Some(colon) = content.iter().position(|b| *b == b':') else {
            return Verdict::Keep;
        };
        if &content[..colon] != b"data" {
            return Verdict::Keep;
        }
        let mut value = &content[colon + 1..];
        if value.first() == Some(&b' ') {
            value = &value[1..];
        }
        let Ok(text) = std::str::from_utf8(value) else {
            self.protocol_error = true;
            return Verdict::Keep;
        };
        if text.trim() == "[DONE]" {
            self.saw_done = true;
            return Verdict::Keep;
        }
        self.absorb_payload(text, first_of_event)
    }

    /// True when the stream is over and was not cleanly terminated.
    pub fn truncated(&self) -> bool {
        !self.saw_done
    }

    /// The stream failed in a way that must end it in-band with
    /// `upstream_stream_failed` (malformed payload or line-buffer overflow).
    /// Neither may fail over: by the time this is true, bytes may already have
    /// reached the client.
    pub fn failed(&self) -> bool {
        self.protocol_error || self.overflowed
    }

    fn overflow(&mut self) {
        self.overflowed = true;
        self.head.clear();
        self.held.clear();
    }

    fn absorb_payload(&mut self, text: &str, first_of_event: bool) -> Verdict {
        let Ok(payload) = serde_json::from_str::<serde_json::Value>(text) else {
            self.protocol_error = true;
            return Verdict::Keep;
        };
        let stripped = self
            .mapping
            .as_ref()
            .and_then(|mapping| mapping.strip.as_ref())
            .is_some_and(|strip| strip.matches(&payload));
        if !stripped && let Some(error) = crate::upstream::detail::provider_error(&payload) {
            self.protocol_error = true;
            self.provider_error = Some(error);
        }
        // Content characters are counted only for frames that reach the
        // client; a withheld frame's payload is metadata, not output.
        if !stripped {
            self.output_chars += content_chars(&payload);
        }
        if let Some(usage) = usage_from_json(&payload, self.mapping.as_ref()) {
            if payload.get("usage").is_some_and(Value::is_object) {
                // A usage-bearing frame replaces the counts seen so far.
                self.usage = Some(usage);
            } else {
                // A cost-only frame (a provider receipt, D88) carries no
                // counts: keep the counts from the usage frame and record
                // this frame's cost beside them.
                let current = self.usage.get_or_insert_with(Usage::default);
                current.reported_cost_usd = usage.reported_cost_usd;
            }
        }
        if stripped {
            return match first_of_event {
                true => Verdict::StripEvent,
                false => Verdict::StripLine,
            };
        }
        Verdict::Keep
    }
}

/// Extracts `usage` and content characters from a non-streaming response body
/// and reports the provider's error object (or a synthetic one for an
/// unparseable body), mirroring what [`SseInspector`] does for streams.
/// Content characters: `choices[].message.content` (plus `reasoning`), never
/// the JSON scaffolding (review M1). A provider mapping (D88) lets the cost
/// come from the configured paths.
pub fn inspect_json_body(
    body: &[u8],
    reported: Option<&CompiledReportedCost>,
) -> (Option<Usage>, usize, Option<ProviderError>) {
    let text = String::from_utf8_lossy(body);
    match serde_json::from_str::<serde_json::Value>(&text) {
        Err(_) => (
            None,
            0,
            Some(ProviderError {
                code: None,
                message: "the response body was not valid JSON".to_string(),
            }),
        ),
        Ok(payload) => (
            usage_from_json(&payload, reported),
            content_chars(&payload),
            crate::upstream::detail::provider_error(&payload),
        ),
    }
}

/// A `data:` line shorter than this is forwarded without waiting for its
/// payload to be complete.
const HELD_LINE_BYTES: usize = 256;

/// True when `payload` (the text after `data: `) starts a JSON value that is
/// not complete yet: it begins with `{` and does not parse as JSON.
fn payload_incomplete(payload: &[u8]) -> bool {
    payload.first() == Some(&b'{') && serde_json::from_slice::<serde_json::Value>(payload).is_err()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reported_cost::{CompiledReportedCost, ReportedCostConfig};

    /// Feeds `bytes` in one chunk and returns what would be forwarded.
    fn feed(inspector: &mut SseInspector, bytes: &[u8]) -> Vec<u8> {
        inspector.forward(bytes)
    }

    fn mapping(paths: &[&str], strip: &[&str]) -> CompiledReportedCost {
        let config = ReportedCostConfig {
            request_headers: Default::default(),
            paths: paths.iter().map(|path| path.to_string()).collect(),
            strip_paths: strip.iter().map(|path| path.to_string()).collect(),
        };
        CompiledReportedCost::compile(&config)
            .expect("compiles")
            .expect("non-empty")
    }

    #[test]
    fn extracts_full_usage_from_the_final_chunk() {
        let mut inspector = SseInspector::new();
        feed(
            &mut inspector,
            b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
        );
        assert!(inspector.usage.is_none());
        feed(
            &mut inspector,
            b"data: {\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\
             \"prompt_tokens_details\":{\"cached_tokens\":3,\"cache_creation_tokens\":2},\
             \"completion_tokens_details\":{\"reasoning_tokens\":4},\"cost\":0.00123}}\n\n",
        );
        feed(&mut inspector, b"data: [DONE]\n\n");
        assert!(!inspector.truncated());
        assert!(!inspector.protocol_error);
        assert_eq!(
            inspector.usage,
            Some(Usage {
                input_tokens: Some(11),
                output_tokens: Some(7),
                cache_read_tokens: Some(3),
                cache_write_tokens: Some(2),
                reasoning_tokens: Some(4),
                reported_cost_usd: Some(0.00123),
            })
        );
    }

    #[test]
    fn missing_fields_stay_none_and_null_usage_is_missing() {
        let mut inspector = SseInspector::new();
        feed(
            &mut inspector,
            b"data: {\"usage\":{\"prompt_tokens\":5}}\n\n",
        );
        assert_eq!(
            inspector.usage,
            Some(Usage {
                input_tokens: Some(5),
                output_tokens: None,
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
                reported_cost_usd: None,
            })
        );

        let mut null_usage = SseInspector::new();
        feed(&mut null_usage, b"data: {\"usage\":null}\n\n");
        assert!(null_usage.usage.is_none(), "null usage is missing usage");

        // OpenRouter-style cache creation lives under a different key.
        let mut openrouter = SseInspector::new();
        feed(
            &mut openrouter,
            b"data: {\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\
             \"prompt_tokens_details\":{\"cache_creation_input_tokens\":9}}}\n\n",
        );
        assert_eq!(openrouter.usage.unwrap().cache_write_tokens, Some(9));
    }

    #[test]
    fn hostile_usage_counts_are_clamped_never_negative() {
        // A lying upstream: negative counts and i64 extremes. The parse clamps
        // to 0 so no downstream arithmetic can credit a budget or overflow
        // (review M2).
        let mut hostile = SseInspector::new();
        feed(
            &mut hostile,
            b"data: {\"usage\":{\"prompt_tokens\":-5000000,\"completion_tokens\":-1,\
             \"prompt_tokens_details\":{\"cached_tokens\":-3,\"cache_creation_tokens\":-4},\
             \"completion_tokens_details\":{\"reasoning_tokens\":-9223372036854775808}}}\n\n",
        );
        assert_eq!(
            hostile.usage,
            Some(Usage {
                input_tokens: Some(0),
                output_tokens: Some(0),
                cache_read_tokens: Some(0),
                cache_write_tokens: Some(0),
                reasoning_tokens: Some(0),
                reported_cost_usd: None,
            }),
            "negative counts book 0, never a credit"
        );

        // Absurd but non-negative extremes parse without wrapping.
        let mut extreme = SseInspector::new();
        feed(
            &mut extreme,
            b"data: {\"usage\":{\"prompt_tokens\":9223372036854775807,\
             \"completion_tokens\":9223372036854775807,\
             \"completion_tokens_details\":{\"reasoning_tokens\":9223372036854775807}}}\n\n",
        );
        let usage = extreme.usage.expect("usage");
        assert_eq!(usage.input_tokens, Some(i64::MAX));
        assert_eq!(usage.reasoning_tokens, Some(i64::MAX));
    }

    #[test]
    fn provider_cost_is_optional_and_rejects_hostile_values() {
        let usage_of = |payload: &str| {
            let mut inspector = SseInspector::new();
            feed(&mut inspector, format!("data: {payload}\n\n").as_bytes());
            inspector.usage
        };

        // A plain number is kept; a known zero stays zero.
        assert_eq!(
            usage_of(r#"{"usage":{"cost":0.00123}}"#)
                .unwrap()
                .reported_cost_usd,
            Some(0.00123)
        );
        assert_eq!(
            usage_of(r#"{"usage":{"cost":0}}"#)
                .unwrap()
                .reported_cost_usd,
            Some(0.0)
        );
        // Absent, null, a string, and a negative number are all unknown: the
        // value can only ever inform the operator, never credit a budget.
        assert_eq!(usage_of(r#"{"usage":{}}"#).unwrap().reported_cost_usd, None);
        assert_eq!(
            usage_of(r#"{"usage":{"cost":null}}"#)
                .unwrap()
                .reported_cost_usd,
            None
        );
        assert_eq!(
            usage_of(r#"{"usage":{"cost":"0.5"}}"#)
                .unwrap()
                .reported_cost_usd,
            None
        );
        assert_eq!(
            usage_of(r#"{"usage":{"cost":-1.0}}"#)
                .unwrap()
                .reported_cost_usd,
            None
        );
        // martllm names the same amount `cost_usd`; `cost` wins when both exist
        // (D82).
        assert_eq!(
            usage_of(r#"{"usage":{"cost_usd":0.00000375}}"#)
                .unwrap()
                .reported_cost_usd,
            Some(0.00000375)
        );
        assert_eq!(
            usage_of(r#"{"usage":{"cost":0.5,"cost_usd":0.7}}"#)
                .unwrap()
                .reported_cost_usd,
            Some(0.5)
        );
        assert_eq!(
            usage_of(r#"{"usage":{"cost_usd":-0.5}}"#)
                .unwrap()
                .reported_cost_usd,
            None
        );
        assert_eq!(
            usage_of(r#"{"usage":{"cost_usd":"0.5"}}"#)
                .unwrap()
                .reported_cost_usd,
            None
        );
    }

    #[test]
    fn line_split_across_chunks_is_parsed_once() {
        let mut inspector = SseInspector::new();
        feed(&mut inspector, b"data: {\"usage\":{\"prom");
        assert!(inspector.usage.is_none(), "no complete line yet");
        feed(&mut inspector, b"pt_tokens\":5}}\n\ndata: [DONE]\n\n");
        assert_eq!(inspector.usage.unwrap().input_tokens, Some(5));
        assert!(inspector.saw_done);
    }

    #[test]
    fn malformed_and_error_payloads_are_protocol_errors() {
        let mut malformed = SseInspector::new();
        feed(&mut malformed, b"data: {not json\n\n");
        assert!(malformed.protocol_error);
        assert!(malformed.failed());
        assert!(malformed.truncated(), "no [DONE] was seen");

        let mut error_event = SseInspector::new();
        feed(
            &mut error_event,
            b"data: {\"error\":{\"message\":\"boom\"}}\n\n",
        );
        assert!(
            error_event.protocol_error,
            "upstream error events are failures"
        );
        assert_eq!(
            error_event
                .provider_error
                .as_ref()
                .map(|error| error.message.as_str()),
            Some("boom")
        );

        let mut ok = SseInspector::new();
        feed(
            &mut ok,
            b": keep-alive\n\nevent: message\ndata: {\"usage\":{}}\n\n",
        );
        assert!(
            !ok.protocol_error,
            "comments, blank lines, and other fields are fine"
        );
    }

    #[test]
    fn output_chars_count_content_not_json_scaffolding() {
        // 39 characters on the wire, one content character: the estimate must
        // see the "x", not the frame around it (review M1).
        let frame = r#"{"choices":[{"delta":{"content":"x"}}]}"#;
        assert_eq!(frame.chars().count(), 39);

        let mut inspector = SseInspector::new();
        feed(&mut inspector, format!("data: {frame}\n\n").as_bytes());
        feed(&mut inspector, b"data: [DONE]\n\n");
        assert_eq!(inspector.output_chars, 1, "content only, not {frame}");

        // `reasoning` counts too; empty and non-content fields do not.
        let mut reasoning = SseInspector::new();
        feed(
            &mut reasoning,
            b"data: {\"choices\":[{\"delta\":{\"reasoning\":\"abcd\"}}]}\n\n",
        );
        feed(
            &mut reasoning,
            b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
        );
        assert_eq!(reasoning.output_chars, 4);

        // A non-streaming body mirrors the stream: "hello", not 43 characters.
        let body = br#"{"choices":[{"message":{"content":"hello"}}]}"#;
        let (usage, chars, error) = inspect_json_body(body, None);
        assert!(usage.is_none(), "no usage field means no usage");
        assert_eq!(chars, 5);
        assert!(error.is_none());
        let (_, chars, error) = inspect_json_body(b"not json", None);
        assert_eq!(chars, 0, "unparseable bodies claim no content");
        assert!(error.is_some(), "an unparseable body is a body failure");
        let (usage, _, error) = inspect_json_body(br#"{"error":{"message":"x"}}"#, None);
        assert!(usage.is_none());
        assert_eq!(error.expect("error").message, "x");
    }

    #[test]
    fn a_single_huge_line_overflows_the_line_cap() {
        // One complete line larger than the cap, fed in two pushes.
        let huge = format!("data: {}\n\n", "x".repeat(MAX_LINE_BYTES + 1));
        let (head, tail) = huge.split_at(MAX_LINE_BYTES / 2);

        let mut inspector = SseInspector::new();
        feed(&mut inspector, head.as_bytes());
        assert!(!inspector.overflowed, "half a line fits");
        feed(&mut inspector, tail.as_bytes());
        assert!(inspector.overflowed, "the completed line is over the cap");
        assert!(inspector.failed());
        assert_eq!(
            inspector.output_chars, 0,
            "nothing is inspected after overflow"
        );

        // Once overflowed the inspector stays done: later pushes are ignored.
        feed(
            &mut inspector,
            b"data: {\"usage\":{\"prompt_tokens\":5}}\n\n",
        );
        assert!(inspector.usage.is_none());
    }

    #[test]
    fn cr_only_line_endings_overflow_the_cap_too() {
        // SSE lines separated by bare CR never form a `\n`-terminated line, so
        // without the cap they would accumulate forever.
        let cr_line = format!("data: {}\r", "y".repeat(128));
        let mut inspector = SseInspector::new();
        let mut fed = 0;
        while fed <= MAX_LINE_BYTES {
            feed(&mut inspector, cr_line.as_bytes());
            fed += cr_line.len();
        }
        assert!(
            inspector.overflowed,
            "unterminated lines are capped at 1 MiB"
        );
        assert!(inspector.failed());
    }

    const RECEIPT: &str = r#"{"type":"response.vendor.receipt","object":"chat.completion","receipt":{"route":{"billing":{"amount_usd":"0.012345","status":"final"}}}}"#;
    const OPENING: &str = r#"{"type":"response.vendor.request","receipt":{"request_id":"r1"}}"#;

    #[test]
    fn configured_paths_read_a_cost_from_a_cost_only_frame_and_strip_it() {
        let mapping = mapping(&["$.receipt.route.billing.amount_usd"], &["$.receipt"]);
        let mut inspector = SseInspector::with_mapping(Some(mapping));
        let stream = format!(
            "data: {OPENING}\n\ndata: {{\"choices\":[{{\"delta\":{{\"content\":\"hi\"}}}}]}}\n\ndata: {{\"usage\":{{\"prompt_tokens\":3,\"completion_tokens\":1}}}}\n\n: keep-alive\n\ndata: {RECEIPT}\n\ndata: [DONE]\n\n"
        );
        let forwarded = feed(&mut inspector, stream.as_bytes());
        let forwarded = String::from_utf8(forwarded).expect("utf8");
        assert!(forwarded.contains("\"content\":\"hi\""), "content passes");
        assert!(forwarded.contains("\"prompt_tokens\":3"), "usage passes");
        assert!(forwarded.contains(": keep-alive"), "comments pass");
        assert!(forwarded.contains("data: [DONE]"), "[DONE] passes");
        assert!(!forwarded.contains("receipt"), "receipt is withheld");
        assert!(
            !forwarded.contains("\n\n\n"),
            "the receipt's separator is dropped too: {forwarded:?}"
        );
        assert!(inspector.saw_done);
        assert!(
            !inspector.protocol_error,
            "a withheld frame is not an error"
        );
        let usage = inspector.usage.expect("usage");
        assert_eq!(usage.input_tokens, Some(3));
        assert_eq!(usage.reported_cost_usd, Some(0.012345));
        assert_eq!(
            inspector.output_chars, 2,
            "content of forwarded frames only"
        );
    }

    #[test]
    fn a_late_receipt_replaces_an_earlier_amount_and_null_is_skipped() {
        let mapping = mapping(&["$.receipt.route.billing.amount_usd"], &[]);
        let mut inspector = SseInspector::with_mapping(Some(mapping));
        let pending = r#"{"type":"response.vendor.receipt","receipt":{"route":{"billing":{"amount_usd":null}}}}"#;
        let provisional = r#"{"receipt":{"route":{"billing":{"amount_usd":"0.001"}}}}"#;
        feed(
            &mut inspector,
            format!("data: {pending}\n\ndata: {provisional}\n\n").as_bytes(),
        );
        assert_eq!(
            inspector.usage.as_ref().and_then(|u| u.reported_cost_usd),
            Some(0.001)
        );
        feed(&mut inspector, format!("data: {RECEIPT}\n\n").as_bytes());
        assert_eq!(
            inspector.usage.as_ref().and_then(|u| u.reported_cost_usd),
            Some(0.012345),
            "the final receipt wins"
        );
        assert_eq!(
            inspector.output_chars, 0,
            "receipt frames carry no content characters"
        );
    }

    #[test]
    fn a_split_receipt_frame_is_withheld_and_still_inspected() {
        let mapping = mapping(&["$.receipt.route.billing.amount_usd"], &["$.receipt"]);
        let mut inspector = SseInspector::with_mapping(Some(mapping));
        let stream = format!(
            "data: {}\n\ndata: {RECEIPT}\n\ndata: [DONE]\n\n",
            r#"{"choices":[{"delta":{"content":"ok"}}]}"#
        );
        // Feed byte by byte: every chunk boundary lands inside a line.
        let mut forwarded = Vec::new();
        for chunk in stream.as_bytes().chunks(3) {
            forwarded.extend(inspector.forward(chunk));
        }
        let forwarded = String::from_utf8(forwarded).expect("utf8");
        assert!(!forwarded.contains("receipt"));
        assert!(forwarded.contains("\"content\":\"ok\""));
        assert!(forwarded.ends_with("data: [DONE]\n\n"), "{forwarded:?}");
        assert_eq!(
            inspector.usage.as_ref().and_then(|u| u.reported_cost_usd),
            Some(0.012345)
        );
        assert!(inspector.saw_done);
    }

    #[test]
    fn a_long_receipt_frame_is_withheld_while_a_long_content_line_passes() {
        let mapping = mapping(&["$.receipt.route.billing.amount_usd"], &["$.receipt"]);
        let big = "x".repeat(HELD_LINE_BYTES * 2);
        let receipt = format!(
            r#"{{"receipt":{{"route":{{"note":"{big}","billing":{{"amount_usd":"1.5"}}}}}}}}"#
        );
        let content = format!(r#"{{"choices":[{{"delta":{{"content":"{big}"}}}}]}}"#);
        let mut inspector = SseInspector::with_mapping(Some(mapping));
        let stream = format!("data: {content}\n\ndata: {receipt}\n\ndata: [DONE]\n\n");
        // Odd chunk sizes so lines split across chunks after the hold begins.
        let mut forwarded = Vec::new();
        for chunk in stream.as_bytes().chunks(1000) {
            forwarded.extend(inspector.forward(chunk));
        }
        let forwarded = String::from_utf8(forwarded).expect("utf8");
        assert!(
            forwarded.contains(&content),
            "the long content line is forwarded whole"
        );
        assert!(!forwarded.contains("amount_usd"));
        assert!(forwarded.ends_with("data: [DONE]\n\n"));
        assert_eq!(
            inspector.usage.as_ref().and_then(|u| u.reported_cost_usd),
            Some(1.5)
        );
    }

    #[test]
    fn a_withheld_frame_after_another_line_of_its_event_drops_only_that_line() {
        let mapping = mapping(&["$.billing.cost"], &["$.billing"]);
        let mut inspector = SseInspector::with_mapping(Some(mapping));
        let stream = "event: message\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\ndata: {\"billing\":{\"cost\":0.5}}\n\n";
        let forwarded = feed(&mut inspector, stream.as_bytes());
        let forwarded = String::from_utf8(forwarded).expect("utf8");
        assert!(!forwarded.contains("billing"));
        // The leading `event: message` of the second event was already
        // forwarded before its data line was known to be withheld.
        assert!(forwarded.contains("\"content\":\"a\""));
        assert_eq!(
            inspector.usage.as_ref().and_then(|u| u.reported_cost_usd),
            Some(0.5)
        );
        assert!(!inspector.protocol_error);
    }
}
