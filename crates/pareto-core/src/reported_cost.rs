//! Provider-agnostic reported-cost mapping (D88).
//!
//! Some OpenAI-compatible upstreams report what they charged for a request in
//! their own shape instead of OpenRouter's `usage.cost`: a separate JSON field
//! in a buffered body, a nonstandard `usage` key (D82), or a dedicated frame
//! in an SSE stream that the client only receives after opting in with a
//! request header.
//!
//! An operator configures, per provider:
//!
//! * `request_headers` — extra headers sent on every inference request to
//!   this provider (e.g. `x-receipt: 1`). They rank below the
//!   credential and offering headers, which keep their existing precedence.
//! * `paths` — ordered numeric expressions evaluated against each JSON
//!   payload seen on the response (the buffered body, or every SSE `data:`
//!   payload). The first expression producing a non-negative, finite number
//!   wins; a later payload (such as a final receipt frame) replaces an
//!   earlier value. A string amount (`"0.012345"`) is accepted; `null`,
//!   negative, non-finite, or unparseable values are skipped.
//! * `strip_paths` — lone paths marking SSE frames that are consumed by the
//!   gateway but not forwarded to the client. A frame whose JSON payload has
//!   a non-null value at any path is dropped; text chunks carry no such path
//!   and pass through untouched.
//!
//! The extracted value lands in `usage_events.reported_cost_usd` beside the
//! computed cost (D79) and never drives budgets, token caps, or routing.
//! Without a configuration the parser keeps its built-in `usage.cost` /
//! `usage.cost_usd` fallback exactly as before.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use crate::catalog::{CatalogError, headers};
use crate::expression::{self, Expression};

/// Maximum number of cost paths one provider may configure.
pub const MAX_COST_PATHS: usize = 16;
/// Maximum number of frame-strip paths one provider may configure.
pub const MAX_STRIP_PATHS: usize = 16;

/// Per-provider reported-cost mapping, stored in `providers.reported_cost_json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ReportedCostConfig {
    /// Extra request headers for inference calls to this provider. Values are
    /// plain configuration (not credential secrets) and are returned as stored.
    #[serde(default)]
    pub request_headers: BTreeMap<String, String>,
    /// Ordered numeric expressions locating the amount in a response payload.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Lone paths marking SSE frames to hide from the client.
    #[serde(default)]
    pub strip_paths: Vec<String>,
}

impl ReportedCostConfig {
    /// True when nothing is configured (stored as `NULL`).
    pub fn is_empty(&self) -> bool {
        self.request_headers.is_empty() && self.paths.is_empty() && self.strip_paths.is_empty()
    }

    /// Validates and normalizes the configuration. Failure mode:
    /// [`CatalogError::Invalid`] naming the field and the offending value.
    pub fn validate(&self) -> Result<ReportedCostConfig, CatalogError> {
        let header_values: BTreeMap<String, Value> = self
            .request_headers
            .iter()
            .map(|(name, value)| (name.clone(), Value::String(value.clone())))
            .collect();
        let request_headers = headers::normalize(&header_values)?;
        // Credentials and auth headers stay sealed and are sent by the bearer
        // path; accepting one here would store a plaintext secret and shadow
        // the credential's own token.
        if request_headers.contains_key("authorization") {
            return Err(CatalogError::Invalid(
                "reported_cost.request_headers cannot set authorization; put auth headers on the credential instead"
                    .to_string(),
            ));
        }

        if self.paths.len() > MAX_COST_PATHS {
            return Err(CatalogError::Invalid(format!(
                "reported_cost.paths has more than {MAX_COST_PATHS} entries"
            )));
        }
        for (index, path) in self.paths.iter().enumerate() {
            let source = path.trim();
            if source.is_empty() {
                return Err(CatalogError::Invalid(format!(
                    "reported_cost.paths[{index}] must not be empty"
                )));
            }
            expression::parse(source).map_err(|error| {
                CatalogError::Invalid(format!("reported_cost.paths[{index}] {source:?}: {error}"))
            })?;
        }

        if self.strip_paths.len() > MAX_STRIP_PATHS {
            return Err(CatalogError::Invalid(format!(
                "reported_cost.strip_paths has more than {MAX_STRIP_PATHS} entries"
            )));
        }
        for (index, path) in self.strip_paths.iter().enumerate() {
            let source = path.trim();
            if source.is_empty() {
                return Err(CatalogError::Invalid(format!(
                    "reported_cost.strip_paths[{index}] must not be empty"
                )));
            }
            let parsed = expression::parse(source).map_err(|error| {
                CatalogError::Invalid(format!(
                    "reported_cost.strip_paths[{index}] {source:?}: {error}"
                ))
            })?;
            if !expression::is_single_path(&parsed) {
                return Err(CatalogError::Invalid(format!(
                    "reported_cost.strip_paths[{index}] must be a single path such as $.a.b (got {source:?})"
                )));
            }
        }

        Ok(ReportedCostConfig {
            request_headers,
            paths: self
                .paths
                .iter()
                .map(|path| path.trim().to_string())
                .collect(),
            strip_paths: self
                .strip_paths
                .iter()
                .map(|path| path.trim().to_string())
                .collect(),
        })
    }
}

/// Parses a stored column value. Corrupt storage degrades to `None` instead
/// of failing a request path.
pub fn parse(raw: Option<&str>) -> Option<ReportedCostConfig> {
    let raw = raw?;
    serde_json::from_str::<ReportedCostConfig>(raw)
        .ok()
        .filter(|config| !config.is_empty())
}

/// Serializes a validated configuration for `providers.reported_cost_json`;
/// an empty configuration clears the column.
pub fn to_stored(config: &ReportedCostConfig) -> Result<Option<String>, CatalogError> {
    if config.is_empty() {
        return Ok(None);
    }
    serde_json::to_string(config).map(Some).map_err(|error| {
        CatalogError::Invalid(format!("reported_cost could not be stored: {error}"))
    })
}

/// Compiled cost paths: evaluated against each response payload in order.
#[derive(Debug, Clone)]
pub struct CostPaths {
    expressions: Vec<Expression>,
}

impl CostPaths {
    /// Compiles the configured expressions. Failure mode: the first parse
    /// error, prefixed with the entry index.
    pub fn compile(paths: &[String]) -> Result<Self, String> {
        let mut expressions = Vec::with_capacity(paths.len());
        for (index, path) in paths.iter().enumerate() {
            let parsed = expression::parse(path)
                .map_err(|error| format!("reported_cost.paths[{index}] {path:?}: {error}"))?;
            expressions.push(parsed);
        }
        Ok(Self { expressions })
    }

    /// The first non-negative, finite amount this payload yields, if any.
    pub fn extract(&self, payload: &Value) -> Option<f64> {
        self.expressions.iter().find_map(|expression| {
            expression::evaluate(expression, payload)
                .ok()
                .filter(|amount| amount.is_finite() && *amount >= 0.0)
        })
    }

    pub fn is_empty(&self) -> bool {
        self.expressions.is_empty()
    }
}

/// Compiled strip paths: a payload with a non-null value at any of them is a
/// gateway-only frame.
#[derive(Debug, Clone)]
pub struct StripPaths {
    expressions: Vec<Expression>,
}

impl StripPaths {
    /// Compiles the configured lone paths. Failure mode: the first parse
    /// error, prefixed with the entry index.
    pub fn compile(paths: &[String]) -> Result<Self, String> {
        let mut expressions = Vec::with_capacity(paths.len());
        for (index, path) in paths.iter().enumerate() {
            let parsed = expression::parse(path)
                .map_err(|error| format!("reported_cost.strip_paths[{index}] {path:?}: {error}"))?;
            if !expression::is_single_path(&parsed) {
                return Err(format!(
                    "reported_cost.strip_paths[{index}] must be a single path such as $.a.b"
                ));
            }
            expressions.push(parsed);
        }
        Ok(Self { expressions })
    }

    /// True when the payload carries a non-null value at any strip path.
    pub fn matches(&self, payload: &Value) -> bool {
        self.expressions.iter().any(|expression| {
            expression::resolve_value(expression, payload)
                .ok()
                .is_some_and(|value| !value.is_null())
        })
    }

    pub fn is_empty(&self) -> bool {
        self.expressions.is_empty()
    }
}

/// The compiled form of a provider's reported-cost mapping.
#[derive(Debug, Clone)]
pub struct CompiledReportedCost {
    pub paths: CostPaths,
    pub strip: Option<StripPaths>,
    /// Extra request headers from the mapping, normalized. Carried here so
    /// every caller that compiled the mapping (chat, offering test) sends the
    /// same headers.
    pub request_headers: BTreeMap<String, String>,
}

impl CompiledReportedCost {
    /// Compiles the cost and strip paths from a configuration. Returns `None`
    /// when neither list has entries (headers alone need no extraction).
    /// Failure mode: a message naming the bad entry; callers log it and fall
    /// back to the built-in parser.
    pub fn compile(config: &ReportedCostConfig) -> Result<Option<Self>, String> {
        let paths = CostPaths::compile(&config.paths)?;
        let strip = StripPaths::compile(&config.strip_paths)?;
        if paths.is_empty() && strip.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            paths,
            strip: (!strip.is_empty()).then_some(strip),
            request_headers: config.request_headers.clone(),
        }))
    }

    /// True when the payload yields the cost from a configured path (not the
    /// built-in `usage.cost` / `usage.cost_usd` keys).
    pub fn cost_from_paths(&self, payload: &Value) -> Option<f64> {
        (!self.paths.is_empty())
            .then(|| self.paths.extract(payload))
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_headers_expressions_and_strip_paths() {
        let config = ReportedCostConfig {
            request_headers: BTreeMap::from([("X-Receipt".to_string(), "1".to_string())]),
            paths: vec![
                " $.receipt.billing.amount_usd ".to_string(),
                "$.usage.cost * 0.01".to_string(),
            ],
            strip_paths: vec!["$.receipt".to_string()],
        };
        let normalized = config.validate().expect("valid");
        assert_eq!(
            normalized
                .request_headers
                .get("x-receipt")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            normalized.paths,
            vec![
                "$.receipt.billing.amount_usd".to_string(),
                "$.usage.cost * 0.01".to_string()
            ]
        );

        let bad_header = ReportedCostConfig {
            request_headers: BTreeMap::from([("host".to_string(), "x".to_string())]),
            ..Default::default()
        };
        assert!(bad_header.validate().is_err());

        let auth = ReportedCostConfig {
            request_headers: BTreeMap::from([(
                "Authorization".to_string(),
                "Bearer sk-x".to_string(),
            )]),
            ..Default::default()
        };
        assert!(
            auth.validate().is_err(),
            "authorization belongs on the credential"
        );

        let bad_path = ReportedCostConfig {
            paths: vec!["not a path".to_string()],
            ..Default::default()
        };
        assert!(bad_path.validate().is_err());

        let bad_strip = ReportedCostConfig {
            strip_paths: vec!["$.a + 1".to_string()],
            ..Default::default()
        };
        assert!(bad_strip.validate().is_err());
    }

    #[test]
    fn extraction_tries_paths_in_order_and_accepts_string_amounts() {
        let paths =
            CostPaths::compile(&["$.receipt.amount".to_string(), "$.usage.cost".to_string()])
                .expect("compile");
        assert_eq!(paths.extract(&json!({"usage": {"cost": 0.5}})), Some(0.5));
        assert_eq!(
            paths.extract(&json!({"receipt": {"amount": "0.012345"}, "usage": {"cost": 0.5}})),
            Some(0.012345)
        );
        // A negative or unparseable first path falls through to the next.
        assert_eq!(
            paths.extract(&json!({"receipt": {"amount": -1}, "usage": {"cost": 0.25}})),
            Some(0.25)
        );
        assert_eq!(paths.extract(&json!({"usage": {"cost": "n/a"}})), None);
        assert_eq!(paths.extract(&json!({"receipt": {"amount": null}})), None);
    }

    #[test]
    fn strip_paths_match_present_non_null_values_only() {
        let strip = StripPaths::compile(&["$.receipt".to_string()]).expect("compile");
        assert!(strip.matches(&json!({"receipt": {"phase": "final"}})));
        assert!(!strip.matches(&json!({"choices": [{"delta": {"content": "hi"}}]})));
        assert!(!strip.matches(&json!({"receipt": null})));
    }

    #[test]
    fn stored_round_trip_and_empty_is_none() {
        assert_eq!(
            to_stored(&ReportedCostConfig::default()).expect("empty"),
            None
        );
        let config = ReportedCostConfig {
            paths: vec!["$.usage.cost".to_string()],
            ..Default::default()
        };
        let stored = to_stored(&config).expect("serialize").expect("non-empty");
        assert_eq!(parse(Some(&stored)), Some(config));
        assert_eq!(parse(Some("not json")), None);
        assert_eq!(parse(None), None);
    }
}
