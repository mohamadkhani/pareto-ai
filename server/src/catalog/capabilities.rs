//! Capability facts about one offering (decision D67).
//!
//! A capability claim belongs to the thing a request is actually sent to: the
//! offering, which pairs a provider with a model. The same model reached
//! through two providers can accept different parameters, and the
//! model-level `capabilities_json` only ever described the OpenRouter sync.
//!
//! Claims are stored one per `(offering_id, source)` so no source overwrites
//! another's evidence:
//!
//! * [`Source::Declared`] — the provider said so in its own `GET /models`.
//! * [`Source::Manual`] — an operator typed it for this offering.
//! * [`Source::Observed`] — the gateway saw it work on a real request.
//!
//! Reading applies `observed > manual > declared` and returns `None` when no
//! source says anything, because unknown is never taken for "no".

use std::collections::HashMap;

use sqlx::SqlitePool;

use super::CatalogError;
use super::types::V1Reasoning;

/// Where one capability claim came from, lowest authority first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    Declared,
    Manual,
    Observed,
}

impl Source {
    /// Parses a stored source; unknown values are ignored rather than failing
    /// a listing.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "declared" => Some(Self::Declared),
            "manual" => Some(Self::Manual),
            "observed" => Some(Self::Observed),
            _ => None,
        }
    }
}

/// One capability claim as stored, before the sources are merged.
#[derive(Debug, Clone, PartialEq)]
pub struct Claim {
    pub offering_id: String,
    pub source: Source,
    /// `Some(true)`/`Some(false)` when the source states support, `None` when
    /// it says nothing either way.
    pub reasoning: Option<bool>,
    /// Effort labels this source saw accepted. Empty when it states none.
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
}

impl Claim {
    /// This claim as advertised reasoning, or `None` when it states nothing.
    fn as_reasoning(&self) -> Option<V1Reasoning> {
        if self.reasoning.is_none() && self.efforts.is_empty() && self.default_effort.is_none() {
            return None;
        }
        Some(V1Reasoning {
            supported: self.reasoning.unwrap_or(self.efforts.is_empty()),
            efforts: self.efforts.clone(),
            default_effort: self.default_effort.clone(),
        })
    }
}

/// Merges the claims of one offering into what a client is told.
///
/// The strongest source that states reasoning support decides `supported`.
/// Effort labels are the union over every source, because each one is
/// positive evidence that the label was accepted; the default effort is the
/// strongest source that names one.
fn merge(claims: &[Claim]) -> Option<V1Reasoning> {
    let strongest = claims
        .iter()
        .filter_map(|claim| claim.as_reasoning().map(|reasoning| (claim, reasoning)))
        .max_by_key(|(claim, _)| claim.source)?;
    let mut efforts: Vec<String> = Vec::new();
    for claim in claims {
        for effort in &claim.efforts {
            if !efforts.contains(effort) {
                efforts.push(effort.clone());
            }
        }
    }
    Some(V1Reasoning {
        supported: strongest.1.supported,
        efforts,
        default_effort: strongest.1.default_effort,
    })
}

/// Every capability claim of the given offerings, merged per offering.
///
/// One query for the whole set, so a listing does not run N+1. Offerings
/// without a claim are absent from the map: unknown, not "no".
pub async fn reasoning_for_offerings(
    pool: &SqlitePool,
    offering_ids: &[String],
) -> Result<HashMap<String, V1Reasoning>, CatalogError> {
    if offering_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; offering_ids.len()].join(", ");
    let sql = format!(
        "SELECT offering_id, source, reasoning, efforts_json, default_effort \
         FROM offering_capabilities WHERE offering_id IN ({placeholders})"
    );
    let mut query =
        sqlx::query_as::<_, (String, String, Option<i64>, Option<String>, Option<String>)>(&sql);
    for id in offering_ids {
        query = query.bind(id);
    }
    let mut by_offering: HashMap<String, Vec<Claim>> = HashMap::new();
    for (offering_id, source, reasoning, efforts_json, default_effort) in
        query.fetch_all(pool).await?
    {
        let Some(source) = Source::parse(&source) else {
            continue;
        };
        by_offering
            .entry(offering_id.clone())
            .or_default()
            .push(Claim {
                offering_id,
                source,
                reasoning: reasoning.map(|value| value == 1),
                efforts: crate::combos::parse_efforts(efforts_json.as_deref()).unwrap_or_default(),
                default_effort,
            });
    }
    Ok(by_offering
        .iter()
        .filter_map(|(id, claims)| merge(claims).map(|reasoning| (id.clone(), reasoning)))
        .collect())
}

/// The reasoning claim a provider's `GET /models` document states for one
/// entry, using the same rules as the OpenRouter sync.
///
/// Providers publish the *names* of accepted parameters, not the values they
/// accept, so labels are only what those names imply:
///
/// * `reasoning`/`include_reasoning` — the model can reason and can be told
///   not to (`off`), because the request body is forwarded untouched.
/// * an effort dial (`reasoning_effort`, `reasoning.max_tokens`, `verbosity`)
///   — the model takes an effort; OpenAI's documented default is `medium`.
/// * an explicit `{"reasoning": {"efforts": [...], "default_effort": ...}}`
///   object wins over the names; its labels are filtered to the known set.
/// * nothing stated -> `None`, because unknown is not "no".
pub fn declared_from_params(document: Option<&serde_json::Value>) -> Option<V1Reasoning> {
    let document = document?;
    if let Some(explicit) = document.get("reasoning").filter(|value| value.is_object()) {
        let efforts: Vec<String> = explicit
            .get("efforts")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_ascii_lowercase)
                    .filter(|label| crate::combos::EFFORT_LABELS.contains(&label.as_str()))
                    .collect()
            })
            .unwrap_or_default();
        let default_effort = explicit
            .get("default_effort")
            .and_then(serde_json::Value::as_str)
            .map(str::to_ascii_lowercase)
            .filter(|label| crate::combos::EFFORT_LABELS.contains(&label.as_str()));
        return Some(V1Reasoning {
            supported: explicit
                .get("supported")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true),
            efforts,
            default_effort,
        });
    }
    let parameters = document.get("supported_parameters")?.as_array()?;
    let has = |name: &str| {
        parameters
            .iter()
            .filter_map(serde_json::Value::as_str)
            .any(|parameter| parameter == name)
    };
    let reasons = has("reasoning") || has("include_reasoning");
    let dial = has("reasoning_effort") || has("reasoning.max_tokens") || has("verbosity");
    if !reasons && !dial {
        return None;
    }
    Some(V1Reasoning {
        supported: true,
        efforts: if reasons {
            vec!["off".to_string()]
        } else {
            Vec::new()
        },
        default_effort: dial.then(|| "medium".to_string()),
    })
}

/// Replaces every `declared` claim of one offering with what its provider just
/// published. A provider that states nothing stores nothing, so the other
/// sources keep speaking.
pub async fn replace_declared(
    conn: &mut sqlx::SqliteConnection,
    offering_id: &str,
    reasoning: Option<&V1Reasoning>,
) -> Result<(), CatalogError> {
    sqlx::query("DELETE FROM offering_capabilities WHERE offering_id = ? AND source = 'declared'")
        .bind(offering_id)
        .execute(&mut *conn)
        .await?;
    let Some(reasoning) = reasoning else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO offering_capabilities \
           (offering_id, source, reasoning, efforts_json, default_effort, updated_at) \
         VALUES (?, 'declared', ?, ?, ?, ?)",
    )
    .bind(offering_id)
    .bind(i64::from(reasoning.supported))
    .bind(crate::combos::efforts_json(Some(
        reasoning.efforts.as_slice(),
    )))
    .bind(&reasoning.default_effort)
    .bind(super::now_ts())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Stores an operator's claim for one offering. `None` clears it, handing the
/// decision back to the other sources.
pub async fn set_manual(
    conn: &mut sqlx::SqliteConnection,
    offering_id: &str,
    reasoning: Option<&V1Reasoning>,
) -> Result<(), CatalogError> {
    sqlx::query("DELETE FROM offering_capabilities WHERE offering_id = ? AND source = 'manual'")
        .bind(offering_id)
        .execute(&mut *conn)
        .await?;
    let Some(reasoning) = reasoning else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO offering_capabilities \
           (offering_id, source, reasoning, efforts_json, default_effort, updated_at) \
         VALUES (?, 'manual', ?, ?, ?, ?)",
    )
    .bind(offering_id)
    .bind(i64::from(reasoning.supported))
    .bind(crate::combos::efforts_json(Some(
        reasoning.efforts.as_slice(),
    )))
    .bind(&reasoning.default_effort)
    .bind(super::now_ts())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Records positive evidence from a real request: the offering accepted this
/// effort label and reasoned. Adds to `observed`, never removes.
pub async fn observe_effort(
    conn: &mut sqlx::SqliteConnection,
    offering_id: &str,
    effort: &str,
) -> Result<(), CatalogError> {
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT efforts_json FROM offering_capabilities \
         WHERE offering_id = ? AND source = 'observed'",
    )
    .bind(offering_id)
    .fetch_optional(&mut *conn)
    .await?;
    let mut efforts = crate::combos::parse_efforts(existing.as_deref()).unwrap_or_default();
    if efforts.iter().any(|label| label == effort) {
        return Ok(());
    }
    efforts.push(effort.to_string());
    sqlx::query(
        "INSERT INTO offering_capabilities \
           (offering_id, source, reasoning, efforts_json, default_effort, updated_at) \
         VALUES (?, 'observed', 1, ?, NULL, ?) \
         ON CONFLICT (offering_id, source) DO UPDATE SET \
           reasoning = 1, efforts_json = excluded.efforts_json, updated_at = excluded.updated_at",
    )
    .bind(offering_id)
    .bind(crate::combos::efforts_json(Some(efforts.as_slice())))
    .bind(super::now_ts())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(source: Source, supported: bool, efforts: &[&str]) -> Claim {
        Claim {
            offering_id: "o".to_string(),
            source,
            reasoning: Some(supported),
            efforts: efforts.iter().map(|label| (*label).to_string()).collect(),
            default_effort: None,
        }
    }

    fn document(raw: &str) -> serde_json::Value {
        serde_json::from_str(raw).expect("json")
    }

    #[test]
    fn a_reasoning_model_can_at_least_be_told_not_to_reason() {
        let declared = declared_from_params(Some(&document(
            r#"{"supported_parameters":["tools","reasoning"]}"#,
        )))
        .expect("a reasoning model is advertised");
        assert!(declared.supported);
        assert_eq!(declared.efforts, vec!["off".to_string()]);
        assert_eq!(declared.default_effort, None);
    }

    #[test]
    fn an_effort_dial_is_advertised_with_its_documented_default() {
        let dial = declared_from_params(Some(&document(
            r#"{"supported_parameters":["reasoning_effort"]}"#,
        )))
        .expect("an effort dial is advertised");
        assert!(dial.supported);
        assert!(dial.efforts.is_empty(), "no ladder is claimed");
        assert_eq!(dial.default_effort.as_deref(), Some("medium"));
    }

    #[test]
    fn a_provider_that_states_nothing_is_unknown_not_no() {
        // A provider may publish `"supported_parameters": []` for a model its
        // own endpoint accepts `reasoning_effort` for; an empty list must not
        // become a no.
        assert_eq!(
            declared_from_params(Some(&document(r#"{"supported_parameters":[]}"#))),
            None
        );
        assert_eq!(
            declared_from_params(Some(&document(r#"{"supported_parameters":["tools"]}"#))),
            None
        );
        assert_eq!(
            declared_from_params(Some(&document(r#"{"display_name":"X"}"#))),
            None
        );
        assert_eq!(declared_from_params(None), None);
    }

    #[test]
    fn an_explicit_reasoning_object_wins_and_keeps_only_known_labels() {
        let explicit = declared_from_params(Some(&document(
            r#"{"reasoning":{"efforts":["LOW","medium","turbo"],"default_effort":"low"},
                "supported_parameters":["reasoning"]}"#,
        )))
        .expect("explicit reasoning");
        assert!(explicit.supported, "supported defaults to true");
        assert_eq!(
            explicit.efforts,
            vec!["low".to_string(), "medium".to_string()]
        );
        assert_eq!(explicit.default_effort.as_deref(), Some("low"));

        let opt_out = declared_from_params(Some(&document(
            r#"{"reasoning":{"supported":false,"default_effort":"turbo"}}"#,
        )))
        .expect("explicit reasoning");
        assert!(!opt_out.supported);
        assert_eq!(opt_out.default_effort, None);
    }

    #[test]
    fn nothing_stated_is_unknown_not_no() {
        assert_eq!(merge(&[]), None);
        let silent = Claim {
            offering_id: "o".to_string(),
            source: Source::Declared,
            reasoning: None,
            efforts: Vec::new(),
            default_effort: None,
        };
        assert_eq!(merge(&[silent]), None);
    }

    #[test]
    fn the_strongest_source_decides_support_and_labels_are_the_union() {
        let merged = merge(&[
            claim(Source::Declared, false, &["low"]),
            claim(Source::Manual, true, &["high"]),
            claim(Source::Observed, true, &["medium"]),
        ])
        .expect("merged");
        assert!(merged.supported, "observed/manual outrank declared");
        assert_eq!(merged.efforts, ["low", "high", "medium"]);
    }

    #[test]
    fn an_observing_claim_without_labels_still_marks_support() {
        let merged = merge(&[claim(Source::Observed, true, &[])]).expect("merged");
        assert!(merged.supported);
        assert!(merged.efforts.is_empty());
    }
}
