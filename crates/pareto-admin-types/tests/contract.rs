//! Wire-contract tests: every admin response type serializes to the exact JSON
//! the console and `/openapi.json` promise. A renamed, added or removed field
//! fails here.

use pareto_admin_types::{
    AliasListResponse, AliasRowView, BenchmarkSourceStatusView, BenchmarkSyncCountsView,
    BenchmarkSyncResponse, BenchmarkSyncResultView, BenchmarkSyncRunView, BenchmarkSyncStatusView,
    ComboView, CredentialTestView, CredentialView, ImportOutcomeView, MemberView, ModelView,
    OfferingView, PriceView, ProviderView, QualityOverrideView, StickinessView,
};
use pareto_core::connectors::ConnectorSummary;
use serde_json::{Value, json};

fn assert_json<T: serde::Serialize>(value: &T, expected: Value) {
    assert_eq!(
        serde_json::to_value(value).expect("the view serializes"),
        expected
    );
}

fn counts() -> BenchmarkSyncCountsView {
    BenchmarkSyncCountsView {
        published: 10,
        matched: 8,
        matched_models: 8,
        matched_hints: 9,
        skipped_unknown: 1,
        ambiguous: 0,
        failed_pages: 2,
        inserted: 5,
        updated: 2,
        unchanged: 1,
    }
}

fn run() -> BenchmarkSyncRunView {
    BenchmarkSyncRunView {
        id: "run-1".to_string(),
        source: "arena".to_string(),
        status: "success".to_string(),
        started_at: "2026-01-01T00:00:00.000Z".to_string(),
        finished_at: "2026-01-01T00:00:03.000Z".to_string(),
        duration_ms: 3000,
        published: 10,
        matched: 8,
        matched_models: 8,
        matched_hints: 9,
        skipped_unknown: 1,
        ambiguous: 0,
        failed_pages: 2,
        inserted: 5,
        updated: 2,
        unchanged: 1,
        source_url: Some("https://example.test/arena".to_string()),
        error: None,
    }
}

#[test]
fn alias_views() {
    assert_json(
        &AliasRowView {
            id: "a1".to_string(),
            name: "claude-sonnet-4-5".to_string(),
            target: "combo:fast".to_string(),
            target_kind: "combo".to_string(),
            owner: None,
            owner_email: None,
            enabled: true,
            resolves: false,
            editable: true,
            created_at: "2026-01-01T00:00:00.000Z".to_string(),
            updated_at: "2026-01-02T00:00:00.000Z".to_string(),
        },
        json!({
            "id": "a1",
            "name": "claude-sonnet-4-5",
            "target": "combo:fast",
            "target_kind": "combo",
            "owner": null,
            "owner_email": null,
            "enabled": true,
            "resolves": false,
            "editable": true,
            "created_at": "2026-01-01T00:00:00.000Z",
            "updated_at": "2026-01-02T00:00:00.000Z"
        }),
    );
    assert_json(
        &AliasListResponse {
            data: vec![AliasRowView {
                id: "a1".to_string(),
                name: "n".to_string(),
                target: "m".to_string(),
                target_kind: "model".to_string(),
                owner: Some("u1".to_string()),
                owner_email: Some("user@example.test".to_string()),
                enabled: false,
                resolves: true,
                editable: false,
                created_at: "c".to_string(),
                updated_at: "u".to_string(),
            }],
        },
        json!({
            "data": [{
                "id": "a1",
                "name": "n",
                "target": "m",
                "target_kind": "model",
                "owner": "u1",
                "owner_email": "user@example.test",
                "enabled": false,
                "resolves": true,
                "editable": false,
                "created_at": "c",
                "updated_at": "u"
            }]
        }),
    );
}

#[test]
fn provider_views() {
    let base = ProviderView {
        id: "p1".to_string(),
        name: "Provider".to_string(),
        kind: "openai_compatible".to_string(),
        base_url: "https://example.test/v1".to_string(),
        enabled: true,
        preset: None,
        created_at: "c".to_string(),
        updated_at: "u".to_string(),
        last_discovery_at: None,
        last_discovery_created: Some(2),
        last_discovery_unchanged: None,
        connectors: Vec::new(),
        reported_cost: None,
    };
    // `connectors` is skipped when empty; every other optional field is null.
    assert_json(
        &base,
        json!({
            "id": "p1",
            "name": "Provider",
            "kind": "openai_compatible",
            "base_url": "https://example.test/v1",
            "enabled": true,
            "preset": null,
            "created_at": "c",
            "updated_at": "u",
            "last_discovery_at": null,
            "last_discovery_created": 2,
            "last_discovery_unchanged": null,
            "reported_cost": null
        }),
    );
    let connected = ProviderView {
        connectors: vec![ConnectorSummary {
            kind: "catalog".to_string(),
            enabled: true,
            updated_at: "2026-01-01T00:00:00.000Z".to_string(),
        }],
        ..base
    };
    let value = serde_json::to_value(&connected).expect("serializes");
    assert_eq!(
        value["connectors"],
        json!([{
            "kind": "catalog",
            "enabled": true,
            "updated_at": "2026-01-01T00:00:00.000Z"
        }])
    );
}

#[test]
fn credential_views() {
    assert_json(
        &CredentialView {
            id: "c1".to_string(),
            provider_id: "p1".to_string(),
            label: "main".to_string(),
            has_secret: true,
            secret_masked: "********".to_string(),
            header_names: vec!["x-api-key".to_string()],
            max_concurrency: Some(4),
            balance_usd: Some(12.5),
            balance_source: "manual".to_string(),
            balance_updated_at: None,
            balance_updated_by: None,
            balance_low_threshold: Some(2.0),
            balance_available: Some(true),
            balance_currency: Some("USD".to_string()),
            balance_error: None,
            balance_fetched_at: None,
            balance_gate: "warn".to_string(),
            status: "ok".to_string(),
            cooldown_until: None,
            last_tested_at: None,
            created_at: "c".to_string(),
            updated_at: "u".to_string(),
        },
        json!({
            "id": "c1",
            "provider_id": "p1",
            "label": "main",
            "has_secret": true,
            "secret_masked": "********",
            "header_names": ["x-api-key"],
            "max_concurrency": 4,
            "balance_usd": 12.5,
            "balance_source": "manual",
            "balance_updated_at": null,
            "balance_updated_by": null,
            "balance_low_threshold": 2.0,
            "balance_available": true,
            "balance_currency": "USD",
            "balance_error": null,
            "balance_fetched_at": null,
            "balance_gate": "warn",
            "status": "ok",
            "cooldown_until": null,
            "last_tested_at": null,
            "created_at": "c",
            "updated_at": "u"
        }),
    );
    assert_json(
        &CredentialTestView {
            status: "error".to_string(),
            ok: false,
            http_status: Some(401),
            latency_ms: 42,
            error: Some("unauthorized".to_string()),
            tested_at: "t".to_string(),
        },
        json!({
            "status": "error",
            "ok": false,
            "http_status": 401,
            "latency_ms": 42,
            "error": "unauthorized",
            "tested_at": "t"
        }),
    );
}

#[test]
fn catalog_views() {
    assert_json(
        &ModelView {
            id: "m1".to_string(),
            canonical_name: "Model".to_string(),
            family: None,
            modalities_input: Some(vec!["text".to_string()]),
            modalities_output: None,
            context_length: Some(128000),
            max_output_tokens: None,
            capabilities: Some(json!({"display_name": "Model"})),
            enabled: true,
            created_at: "c".to_string(),
            updated_at: "u".to_string(),
        },
        json!({
            "id": "m1",
            "canonical_name": "Model",
            "family": null,
            "modalities_input": ["text"],
            "modalities_output": null,
            "context_length": 128000,
            "max_output_tokens": null,
            "capabilities": {"display_name": "Model"},
            "enabled": true,
            "created_at": "c",
            "updated_at": "u"
        }),
    );
    assert_json(
        &OfferingView {
            id: "o1".to_string(),
            provider_id: "p1".to_string(),
            model_id: "m1".to_string(),
            upstream_model_id: "up".to_string(),
            context_override: None,
            max_output_override: Some(8192),
            enabled: false,
            route: "azure".to_string(),
            route_removed_at: Some("2026-01-03T00:00:00.000Z".to_string()),
            header_names: Vec::new(),
            created_at: "c".to_string(),
            updated_at: "u".to_string(),
        },
        json!({
            "id": "o1",
            "provider_id": "p1",
            "model_id": "m1",
            "upstream_model_id": "up",
            "context_override": null,
            "max_output_override": 8192,
            "enabled": false,
            "route": "azure",
            "route_removed_at": "2026-01-03T00:00:00.000Z",
            "header_names": [],
            "created_at": "c",
            "updated_at": "u"
        }),
    );
    assert_json(
        &PriceView {
            offering_id: "o1".to_string(),
            input_per_m: Some(1.5),
            output_per_m: None,
            cache_read_per_m: Some(0.15),
            cache_write_per_m: None,
            reasoning_per_m: Some(2.5),
            request_fee: None,
            variable_price: true,
            currency: "USD".to_string(),
            source: "manual".to_string(),
            source_url: None,
            fetched_at: Some("f".to_string()),
            updated_by: None,
            created_at: "c".to_string(),
            updated_at: "u".to_string(),
        },
        json!({
            "offering_id": "o1",
            "input_per_m": 1.5,
            "output_per_m": null,
            "cache_read_per_m": 0.15,
            "cache_write_per_m": null,
            "reasoning_per_m": 2.5,
            "request_fee": null,
            "variable_price": true,
            "currency": "USD",
            "source": "manual",
            "source_url": null,
            "fetched_at": "f",
            "updated_by": null,
            "created_at": "c",
            "updated_at": "u"
        }),
    );
}

#[test]
fn combo_views() {
    assert_json(
        &MemberView {
            offering_id: "o1".to_string(),
            weight: 1.5,
        },
        json!({"offering_id": "o1", "weight": 1.5}),
    );
    assert_json(
        &StickinessView {
            enabled: true,
            ttl_seconds: 600,
            key_source: "header".to_string(),
            price_tolerance_pct: 25.0,
        },
        json!({
            "enabled": true,
            "ttl_seconds": 600,
            "key_source": "header",
            "price_tolerance_pct": 25.0
        }),
    );
    assert_json(
        &ComboView {
            id: "cb1".to_string(),
            name: "fast".to_string(),
            strategy: "ordered".to_string(),
            weights: json!({"price": 0.5, "speed": 0.5}),
            preset: None,
            mix_profile: Some("mix".to_string()),
            pool: "members".to_string(),
            min_quality: None,
            max_mix_price_per_m: Some(2.5),
            require_reasoning: Some(true),
            required_efforts: Some(vec!["low".to_string(), "high".to_string()]),
            min_context_length: None,
            default_effort: Some("medium".to_string()),
            price_class: "free".to_string(),
            sort: "price".to_string(),
            sort_2: "quality".to_string(),
            sort_3: "speed".to_string(),
            provider_selection: "cheapest".to_string(),
            members: vec![MemberView {
                offering_id: "o1".to_string(),
                weight: 1.0,
            }],
            enabled: false,
            rr_cursor: 3,
            stickiness: StickinessView {
                enabled: false,
                ttl_seconds: 0,
                key_source: "auto".to_string(),
                price_tolerance_pct: 0.0,
            },
        },
        json!({
            "id": "cb1",
            "name": "fast",
            "strategy": "ordered",
            "weights": {"price": 0.5, "speed": 0.5},
            "preset": null,
            "mix_profile": "mix",
            "pool": "members",
            "min_quality": null,
            "max_mix_price_per_m": 2.5,
            "require_reasoning": true,
            "required_efforts": ["low", "high"],
            "min_context_length": null,
            "default_effort": "medium",
            "price_class": "free",
            "sort": "price",
            "sort_2": "quality",
            "sort_3": "speed",
            "provider_selection": "cheapest",
            "members": [{"offering_id": "o1", "weight": 1.0}],
            "enabled": false,
            "rr_cursor": 3,
            "stickiness": {
                "enabled": false,
                "ttl_seconds": 0,
                "key_source": "auto",
                "price_tolerance_pct": 0.0
            }
        }),
    );
}

#[test]
fn benchmark_and_quality_views() {
    assert_json(
        &ImportOutcomeView {
            inserted: 1,
            updated: 2,
            unchanged: 3,
            skipped_unknown_model: 4,
        },
        json!({
            "inserted": 1,
            "updated": 2,
            "unchanged": 3,
            "skipped_unknown_model": 4
        }),
    );
    assert_json(
        &counts(),
        json!({
            "published": 10,
            "matched": 8,
            "matched_models": 8,
            "matched_hints": 9,
            "skipped_unknown": 1,
            "ambiguous": 0,
            "failed_pages": 2,
            "inserted": 5,
            "updated": 2,
            "unchanged": 1
        }),
    );
    assert_json(
        &BenchmarkSyncResultView {
            source: "arena".to_string(),
            status: "success".to_string(),
            dry_run: false,
            counts: counts(),
            started_at: "s".to_string(),
            finished_at: "f".to_string(),
            duration_ms: 3000,
            source_url: "https://example.test/arena".to_string(),
            error: None,
        },
        json!({
            "source": "arena",
            "status": "success",
            "dry_run": false,
            "counts": {
                "published": 10,
                "matched": 8,
                "matched_models": 8,
                "matched_hints": 9,
                "skipped_unknown": 1,
                "ambiguous": 0,
                "failed_pages": 2,
                "inserted": 5,
                "updated": 2,
                "unchanged": 1
            },
            "started_at": "s",
            "finished_at": "f",
            "duration_ms": 3000,
            "source_url": "https://example.test/arena",
            "error": null
        }),
    );
    assert_json(
        &BenchmarkSyncResponse {
            dry_run: true,
            results: Vec::new(),
        },
        json!({"dry_run": true, "results": []}),
    );
    assert_json(
        &run(),
        json!({
            "id": "run-1",
            "source": "arena",
            "status": "success",
            "started_at": "2026-01-01T00:00:00.000Z",
            "finished_at": "2026-01-01T00:00:03.000Z",
            "duration_ms": 3000,
            "published": 10,
            "matched": 8,
            "matched_models": 8,
            "matched_hints": 9,
            "skipped_unknown": 1,
            "ambiguous": 0,
            "failed_pages": 2,
            "inserted": 5,
            "updated": 2,
            "unchanged": 1,
            "source_url": "https://example.test/arena",
            "error": null
        }),
    );
    assert_json(
        &BenchmarkSourceStatusView {
            source: "arena".to_string(),
            license: "CC BY 4.0".to_string(),
            attribution_url: "https://example.test/arena".to_string(),
            fresh: true,
            status: "success".to_string(),
            counts: Some(counts()),
            error: None,
            finished_at: Some("f".to_string()),
            source_url: None,
            last_run: Some(run()),
        },
        json!({
            "source": "arena",
            "license": "CC BY 4.0",
            "attribution_url": "https://example.test/arena",
            "fresh": true,
            "status": "success",
            "counts": {
                "published": 10,
                "matched": 8,
                "matched_models": 8,
                "matched_hints": 9,
                "skipped_unknown": 1,
                "ambiguous": 0,
                "failed_pages": 2,
                "inserted": 5,
                "updated": 2,
                "unchanged": 1
            },
            "error": null,
            "finished_at": "f",
            "source_url": null,
            "last_run": {
                "id": "run-1",
                "source": "arena",
                "status": "success",
                "started_at": "2026-01-01T00:00:00.000Z",
                "finished_at": "2026-01-01T00:00:03.000Z",
                "duration_ms": 3000,
                "published": 10,
                "matched": 8,
                "matched_models": 8,
                "matched_hints": 9,
                "skipped_unknown": 1,
                "ambiguous": 0,
                "failed_pages": 2,
                "inserted": 5,
                "updated": 2,
                "unchanged": 1,
                "source_url": "https://example.test/arena",
                "error": null
            }
        }),
    );
    assert_json(
        &BenchmarkSyncStatusView {
            ttl_hours: 5,
            sources: Vec::new(),
        },
        json!({"ttl_hours": 5, "sources": []}),
    );
    assert_json(
        &QualityOverrideView {
            model_id: "m1".to_string(),
            score: 1234.5,
        },
        json!({"model_id": "m1", "score": 1234.5}),
    );
}
