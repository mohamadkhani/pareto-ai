//! The caller-facing model list: one visibility rule shared by the
//! OpenAI-compatible `GET /v1/models` and the console page that shows an
//! account its callable model ids.
//!
//! The rule is the request path's own: an offering is advertised only when
//! [`crate::access::available_candidates`] would route a plain request to it
//! (enabled provider/offering/model, route not removed by the sync, the
//! aggregate offering not superseded by a routed sibling, and the caller's
//! grant verdict allowing the model/offering **and one of its credentials**).
//! Combos join the list when at least one of their effective members passes
//! the same credential-aware verdict. Because both sides call the same
//! functions, a model that answers a request cannot be missing from the list,
//! and the list cannot advertise a model the request path would reject.
//!
//! Several offerings can share one callable id (OpenRouter routes of one
//! model, D71). They are merged into one entry so the list never repeats an
//! `id`: limits take the widest value a route offers, modalities are united,
//! and a price or reasoning claim is reported only when every route agrees.

use std::collections::{HashMap, HashSet};

use crate::AppState;
use crate::access;
use crate::auth::Role;
use pareto_core::catalog::{self, V1Model, V1Reasoning};
use pareto_core::chat;
use pareto_core::combos;
use pareto_core::error::ApiError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ListingError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("catalog error: {0}")]
    Catalog(#[from] catalog::CatalogError),
    #[error("combo resolution failed: {0}")]
    Combo(#[from] combos::ComboError),
    #[error("alias resolution failed: {0}")]
    Alias(#[from] pareto_core::aliases::AliasError),
    #[error("resolving the request path's candidates failed")]
    Chat,
}

impl ListingError {
    /// Maps the domain error onto the uniform API shape. The catalog's own
    /// errors keep their meaning; everything else is a logged `500`.
    pub(crate) fn into_api_error(self, rid: Option<String>) -> ApiError {
        match self {
            ListingError::Catalog(error) => error.into_api_error(rid),
            ListingError::Alias(error) => error.into_api_error(rid),
            other => ApiError::internal("listing models", other).with_request_id(rid),
        }
    }
}

/// Every model and combo the caller may use right now, exactly as the request
/// path sees them. Failure mode: [`ListingError`] (a `500` for the caller).
pub(crate) async fn list_for(
    state: &AppState,
    role: Role,
    user_id: &str,
    api_key_id: Option<&str>,
) -> Result<Vec<V1Model>, ListingError> {
    // The combo visibility check below needs the same grant rows, so load
    // them once and share them with the candidate resolver.
    let grants = access::Grants::load(&state.pool, user_id, api_key_id).await?;
    let candidates =
        access::available_candidates_with_grants(state, role, user_id, api_key_id, &grants)
            .await
            .map_err(|_| ListingError::Chat)?;
    let entries = catalog::list_v1_models(&state.pool).await?;
    let by_offering: HashMap<&str, &V1Model> = entries
        .iter()
        .map(|entry| (entry.offering_id.as_str(), &entry.model))
        .collect();

    let mut data: Vec<V1Model> = Vec::new();
    let mut position: HashMap<String, usize> = HashMap::new();
    for candidate in &candidates {
        let Some(model) = by_offering.get(candidate.offering_id.as_str()) else {
            // The candidate loader and the catalog query share one serving
            // predicate; a miss would mean they drifted. Skip quietly rather
            // than fail the whole listing.
            tracing::warn!(
                offering_id = %candidate.offering_id,
                "a routable offering was absent from the catalog listing"
            );
            continue;
        };
        match position.get(&model.id) {
            Some(&index) => merge(&mut data[index], model),
            None => {
                position.insert(model.id.clone(), data.len());
                data.push((*model).clone());
            }
        }
    }

    let app_state = state.clone();
    let combos = combos::list_v1_entries_with(&state.pool, move |combo| {
        let state = app_state.clone();
        // A resolution failure must not fall back to a different member set:
        // return an empty effective list so the combo is hidden, the same
        // outcome the request path would produce.
        Box::pin(async move {
            Some(
                chat::combo_effective_members(&state.engine, combo)
                    .await
                    .unwrap_or_default(),
            )
        })
            as std::pin::Pin<
                Box<dyn std::future::Future<Output = Option<Vec<combos::ComboMemberRef>>> + Send>,
            >
    })
    .await?;
    for combo in combos {
        // `members` already holds exactly the offerings the router would
        // choose from; any one of them passing the credential-aware verdict
        // makes the combo usable. With none, advertising it would show a model
        // that always fails.
        let shown = combo.members.iter().any(|member| {
            grants.allows_with_credentials(
                role,
                user_id,
                api_key_id,
                &member.model_id,
                &member.offering_id,
                &member.credential_ids,
            )
        });
        if shown {
            data.push(combo.model);
        }
    }

    // D78/D80: one extra entry per alias the caller can resolve. A personal
    // alias wins over a global one with the same name, and may shadow a real
    // callable id; the global no-shadow rule still hides a global alias that a
    // later discovery replaced.
    let alias_entries = alias_entries(state, &candidates, &mut data, user_id).await?;
    data.extend(alias_entries);
    Ok(data)
}

/// Builds the alias entries for the listing: each mirrors the target's merged
/// entry and carries `alias_of`. An alias whose target has no offering the
/// caller can see is skipped. A personal alias that wins a name removes the
/// real entry with that id from `data`, so the list never repeats an id.
async fn alias_entries(
    state: &AppState,
    candidates: &[access::AvailableCandidate],
    data: &mut Vec<V1Model>,
    user_id: &str,
) -> Result<Vec<V1Model>, ListingError> {
    let aliases = pareto_core::aliases::list_enabled_for(&state.pool, user_id).await?;
    if aliases.is_empty() {
        return Ok(Vec::new());
    }
    // The caller's own aliases come first from the query; the first name wins.
    let mut selected: Vec<pareto_core::aliases::AliasRow> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for alias in aliases {
        if seen.insert(alias.name.to_ascii_lowercase()) {
            selected.push(alias);
        }
    }
    let position: HashMap<String, usize> = data
        .iter()
        .enumerate()
        .map(|(index, model)| (model.id.clone(), index))
        .collect();

    let mut entries = Vec::new();
    let mut shadowed: Vec<String> = Vec::new();
    for alias in selected {
        let personal = alias.owner_subject.is_some();
        let collides = data
            .iter()
            .any(|model| model.id.eq_ignore_ascii_case(&alias.name));
        if collides && !personal {
            tracing::warn!(
                alias = %alias.name,
                "a global alias is shadowed by a callable model id; hiding it from the listing"
            );
            continue;
        }
        if collides {
            // A personal alias owns the name even when its target later becomes
            // invisible or broken: the request path still resolves the alias,
            // so the real entry must not stay in the list.
            shadowed.push(alias.name.clone());
        }
        // The callable id the alias mirrors, when the target is visible.
        let callable_id = match alias.target.strip_prefix(combos::NAMESPACE) {
            Some(_) => position
                .get(alias.target.as_str())
                .map(|_| alias.target.clone()),
            None => candidates
                .iter()
                .find(|candidate| {
                    candidate.upstream_model_id == alias.target
                        || candidate.model_id == alias.target
                        || candidate.canonical_name.eq_ignore_ascii_case(&alias.target)
                })
                .map(|candidate| candidate.upstream_model_id.clone()),
        };
        let Some(callable_id) = callable_id else {
            continue;
        };
        let Some(&index) = position.get(callable_id.as_str()) else {
            continue;
        };
        let alias_name = alias.name.clone();
        let mut entry = data[index].clone();
        entry.id = alias_name.clone();
        entry.name = alias_name;
        entry.alias_of = Some(callable_id);
        entries.push(entry);
    }
    // A personal alias owns the name for this caller; the real id it shadows
    // must not appear twice.
    data.retain(|model| {
        !shadowed
            .iter()
            .any(|name| model.id.eq_ignore_ascii_case(name))
    });
    Ok(entries)
}

/// Folds a second route of the same callable id into the first entry.
fn merge(into: &mut V1Model, other: &V1Model) {
    into.context_length = widest(into.context_length, other.context_length);
    into.max_output_tokens = widest(into.max_output_tokens, other.max_output_tokens);
    union(&mut into.modalities.input, &other.modalities.input);
    union(&mut into.modalities.output, &other.modalities.output);
    if into.price != other.price {
        into.price = None;
    }
    into.reasoning = shared_reasoning(into.reasoning.as_ref(), other.reasoning.as_ref());
}

/// The larger of two known limits; unknown on both sides stays unknown.
fn widest(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

/// Appends the items the target does not already hold, keeping order.
fn union(into: &mut Vec<String>, other: &[String]) {
    for item in other {
        if !into.contains(item) {
            into.push(item.clone());
        }
    }
}

/// The reasoning claim every route shares. A route that states nothing, or
/// states "cannot reason", makes the merged id claim nothing: the router does
/// not filter reasoning per candidate, so the safe value is the common one.
fn shared_reasoning(
    left: Option<&V1Reasoning>,
    right: Option<&V1Reasoning>,
) -> Option<V1Reasoning> {
    let (left, right) = match (left, right) {
        (Some(left), Some(right)) if left.supported && right.supported => (left, right),
        _ => return None,
    };
    let efforts = left
        .efforts
        .iter()
        .filter(|effort| right.efforts.contains(effort))
        .cloned()
        .collect();
    let default_effort = left
        .default_effort
        .clone()
        .filter(|effort| right.default_effort.as_ref() == Some(effort));
    Some(V1Reasoning {
        supported: true,
        efforts,
        default_effort,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pareto_core::catalog::{V1Modalities, V1Price};

    fn model(
        context: Option<i64>,
        input: &[&str],
        price: Option<f64>,
        reasoning: Option<V1Reasoning>,
    ) -> V1Model {
        V1Model {
            id: "brain-1".to_string(),
            name: "Brain 1".to_string(),
            context_length: context,
            max_output_tokens: Some(4096),
            modalities: V1Modalities {
                input: input.iter().map(|item| (*item).to_string()).collect(),
                output: vec!["text".to_string()],
            },
            price: price.map(|input_per_m| V1Price {
                input_per_m: Some(input_per_m),
                output_per_m: None,
                cache_read_per_m: None,
                cache_write_per_m: None,
                reasoning_per_m: None,
                request_fee: None,
                currency: "USD".to_string(),
            }),
            reasoning,
            alias_of: None,
        }
    }

    #[test]
    fn merging_routes_keeps_the_safe_shared_claims() {
        let reasoning = |efforts: &[&str]| V1Reasoning {
            supported: true,
            efforts: efforts.iter().map(|effort| (*effort).to_string()).collect(),
            default_effort: Some("high".to_string()),
        };
        let mut first = model(
            Some(64_000),
            &["text", "image"],
            Some(1.0),
            Some(reasoning(&["low", "high"])),
        );
        let second = model(
            Some(128_000),
            &["text"],
            Some(1.0),
            Some(reasoning(&["high", "max"])),
        );

        merge(&mut first, &second);

        assert_eq!(first.context_length, Some(128_000), "the widest route");
        assert_eq!(
            first.modalities.input,
            ["text", "image"],
            "modalities are united"
        );
        assert_eq!(first.price, second.price, "an agreed price survives");
        let reasoning = first.reasoning.expect("both routes reason");
        assert_eq!(reasoning.efforts, ["high"], "only shared efforts remain");
        assert_eq!(reasoning.default_effort.as_deref(), Some("high"));
    }

    #[test]
    fn merging_routes_drops_a_price_or_claim_they_disagree_on() {
        let reasoning = V1Reasoning {
            supported: true,
            efforts: Vec::new(),
            default_effort: None,
        };
        let mut first = model(Some(64_000), &["text"], Some(1.0), Some(reasoning));
        let second = model(Some(128_000), &["text"], Some(2.0), None);

        merge(&mut first, &second);

        assert_eq!(
            first.price, None,
            "routes with different prices advertise none"
        );
        assert_eq!(
            first.reasoning, None,
            "a route that states nothing makes the id claim nothing"
        );
    }
}
