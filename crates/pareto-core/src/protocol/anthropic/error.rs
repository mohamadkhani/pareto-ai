//! Anthropic error rendering.
//!
//! Every error on the Anthropic surface is `{"type":"error","error":{"type",
//! "message"}}`. The HTTP status is preserved; the type is derived from it per
//! the spec. The OpenAI surface keeps its uniform `{error: {code, message,
//! request_id}}` shape.

use serde_json::{Value, json};

/// The Anthropic error type for an HTTP status.
pub fn error_type(status: u16) -> &'static str {
    match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        402 => "permission_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        500..=599 => "api_error",
        _ => "api_error",
    }
}

/// The Anthropic error type for a pipeline failure code, used for an in-band
/// streaming failure where the HTTP status can no longer change.
pub fn error_type_for_code(code: &str) -> &'static str {
    match code {
        "invalid_request" | "context_length_exceeded" => "invalid_request_error",
        "rate_limited" | "token_cap_exceeded" | "upstream_rate_limited" => "rate_limit_error",
        "model_not_found" => "not_found_error",
        "access_denied" => "permission_error",
        "budget_exceeded" => "permission_error",
        _ => "api_error",
    }
}

/// The error envelope body.
pub fn envelope(error_type: &str, message: &str) -> Value {
    json!({
        "type": "error",
        "error": { "type": error_type, "message": message }
    })
}

/// Appends a code to a message unless the code is the generic one for that
/// status, which would only repeat the envelope type.
pub fn message_with_code(code: &str, message: &str) -> String {
    match code {
        "invalid_request" | "internal" | "unauthorized" | "forbidden" => message.to_string(),
        _ => format!("{code}: {message}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_documented_status_maps_to_its_error_type() {
        assert_eq!(error_type(400), "invalid_request_error");
        assert_eq!(error_type(401), "authentication_error");
        assert_eq!(error_type(402), "permission_error");
        assert_eq!(error_type(403), "permission_error");
        assert_eq!(error_type(404), "not_found_error");
        assert_eq!(error_type(413), "request_too_large");
        assert_eq!(error_type(429), "rate_limit_error");
        assert_eq!(error_type(500), "api_error");
        assert_eq!(error_type(502), "api_error");
        assert_eq!(error_type(504), "api_error");
    }

    #[test]
    fn the_envelope_carries_type_and_message_only() {
        assert_eq!(
            envelope("invalid_request_error", "bad"),
            serde_json::json!({
                "type": "error",
                "error": {"type": "invalid_request_error", "message": "bad"}
            })
        );
    }

    #[test]
    fn a_code_is_only_added_when_it_adds_information() {
        assert_eq!(message_with_code("invalid_request", "bad"), "bad");
        assert_eq!(
            message_with_code("alias_name_taken", "taken"),
            "alias_name_taken: taken"
        );
    }
}
