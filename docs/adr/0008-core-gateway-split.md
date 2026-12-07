# ADR 0008: Split the engine from the gateway and give each host its own migration range

- Status: accepted (implemented 2026-12-07)
- Date: 2026-12-07
- Issues: #1, #2, #3, #4, #8; liria "one database or two"
- Conventions: [AGENTS.md](../../AGENTS.md), liria `docs/adr/0001-boundary.md`
- Implementation inventory: [SPLIT_PLAN.md](../../crates/pareto-core/SPLIT_PLAN.md)

## Verified facts

- `pareto-core` still contains the whole HTTP surface. `crates/pareto-core/src/lib.rs` declares `routes`, `auth`, `users`, `api_keys`, `access`, `access_map`, `setup`, `cli`, `tls`, `static_files`, `bootstrap`, `supervisor` and `config` next to `catalog`, `chat`, `routing`, `upstream`, `usage` and `pricing`; `pareto-gateway` is only `main.rs` plus `provider_cost.rs`.
- `pareto_core::db::open` applies one embedded migrator (`sqlx::migrate!("./migrations")`) and then runs `catalog::repair_duplicate_models` and `connectors::migrate_pointer_fields`. The gateway calls it from `main.rs`; the liria console calls its own `db::open`, which uses `sqlx::migrate!("./migrations")` from `crates/liria-console/migrations`.
- Both migrators write the same, hardcoded `_sqlx_migrations` table. sqlx 0.8.6 exposes no table-name option; it does expose `Migrator::set_ignore_missing`.
- The 32 core migrations create 33 tables. Eight are gateway auth/admin: `users`, `sessions`, `audit_log` (0002), `api_keys`, `grants`, `budgets`, `token_caps`, `reservations` (0005). The other 25 are engine tables.
- liria's 8 migrations create 25 tables. Three names collide with the core set: `sessions` and `api_keys` in `0002_accounts.sql`, and `audit_log` in the same file. All three have liria-specific columns (`sessions.account_id`, `api_keys.account_id` with no `user_id`, `audit_log.actor_account_id`).
- `0005_access_money.sql` is mixed: it creates six gateway tables and alters the engine's `usage_events`. `0016_local_operator.sql` is gateway-only. No applied file can be edited: sqlx verifies checksums on every run.
- Five engine-table columns reference `users`, so an engine-only schema cannot keep them: `provider_credentials.balance_updated_by`, `prices.updated_by` (0003, carried through the 0015 rebuild), `usage_events.user_id` (0004), `model_quality_overrides.updated_by` (0007), `provider_connectors.updated_by` (0015).
- Production engine code reads gateway tables in two places only: `chat.rs` loads `grants` through `access::Grants::load`, and `catalog/audit` writes `audit_log` and reads `users.is_placeholder`. The remaining `auth` uses in engine modules are `auth::TS_FMT` (a timestamp-format constant) and, in `#[cfg(test)]` code, `auth::Role`.
- `chat.rs` never reads `sessions` or `api_keys`; the caller arrives as `auth::DataPlaneAuth` -> `api_keys::KeyContext` from the extractor.
- `RateCard` and `Quota` exist (`rate_card.rs`, `quota.rs`) and `pareto-gateway::provider_cost` implements both, but `chat.rs` still calls `money::open_reservation` and `money::settle_reservation` directly.
- `Quota::settle` currently opens its own transaction; `chat::settle` already owns one transaction that writes `usage_events`, `request_logs`, the reservation, `usage_daily` and `telemetry_attempts`.
- The verified suite is 767 tests in `pareto-core` and 3 in `pareto-gateway`. Grouping by module, 244 are gateway tests, 47 belong to mixed modules, and 476 are engine tests.

## Decision

1. **`pareto-core` is the engine.** It owns catalog, routing, upstream adapters, the chat pipeline, raw usage, provider pricing, provider events, credential secrets, and the `RateCard`/`Quota`/`ModelAccess` seams. It contains no route, session, API-key, admin, TLS, setup, or process entry-point code; the tokio-only restart policy (`supervisor`) stays shared because both hosts supervise engine jobs.
2. **`pareto-gateway` is the HTTP host.** It owns routes, auth, users, API keys, grants, budgets, setup, bootstrap, CLI, TLS, static files, the process entry point, and the embedded-UI feature. It depends on `pareto-core`, never the reverse, and `liria-console` depends on `pareto-core` only. Reason: liria's ADR 0001 fixes the one-way edge so the open-source build never compiles commercial code.
3. **The engine never authenticates.** The host authenticates, resolves a subject id, loads the access data, and passes a `CallContext { request_id, subject_id, api_key_id, access: &dyn ModelAccess, throttle, ... }` to `Engine::chat`. Reason: `users`, `sessions` and `api_keys` are gateway tables; an engine that queried them could not run on a liria database, which has none of the three.
4. **Model access is a per-request trait, not a table read.** `ModelAccess::allows(CandidateRef { model_id, offering_id, provider_id, credential_id })` replaces `access::Grants::load` inside `chat` and `listing`. The gateway implements it from `grants` and `Role`; liria implements it from `sellable_models`, `plan_models`, and `allowed_providers`. Reason: the access rule needs the caller's plan and role, which only the host knows, and `grants` is a gateway table.
5. **Audit is a sink, not a table write.** `Actor` gains `audit: &dyn AuditSink`, and `catalog::audit` delegates to it. The gateway's sink keeps writing `audit_log` (including the `insecure` flag); liria's writes `catalog_audit_log`. Reason: `audit_log` exists in both databases with different shapes, so the engine cannot own it, and the audit row must commit in the same transaction as the mutation.
6. **Quota settlement joins the engine transaction.** `Quota::settle` takes `&mut sqlx::Transaction<'_, Sqlite>` and must not begin its own. The engine passes a provider-cost `RateCard` built from the resolved `prices` row; `usage_events.cost_usd` stays provider cost. Reason: liria's acceptance requires the credit charge and the usage row to commit together, and the sale price must never leak into provider cost.
7. **Version ranges replace one shared sequence.** Gateway keeps `0001`–`0032` unchanged and gains `5001`+ for forward gateway-only changes. Engine gets `1001`+ where `1001` is a squashed engine-only baseline (25 tables, final shape, no `users` foreign keys). Liria renumbers `0001`–`0008` to `2001`–`2008`. Each host applies core plus its own set with `ignore_missing(true)`. Reason: `_sqlx_migrations` is one table shared by every host, and `0001`–`0032` must keep their checksums.
8. **`1001` is idempotent by construction.** Every DDL statement is `CREATE TABLE IF NOT EXISTS` or `CREATE INDEX IF NOT EXISTS` built from the final schema, and the single `db_meta` seed uses `ON CONFLICT DO NOTHING`, so it is a no-op on a gateway database that already ran `0001`–`0032`, and it builds a complete engine schema on a fresh liria database. Reason: the gateway must apply new engine migrations without a second schema definition, and liria must be able to start from an empty file.
9. **Engine configuration is constructed, not parsed.** `EngineConfig` carries the timezone, master key, data directory, body limit, timeouts, breaker, telemetry refresh and mix profile. The gateway maps `GATEWAY_*` onto it; liria maps `PARETO_*`. Listen address, TLS, cookies, trusted proxies, setup flags and the admin bootstrap stay in the gateway's `Config`. Reason: the engine must not read variables named after a host that may not be running.
10. **The test split is a move, not a deletion.** Tests move with their module, and the union must stay at 770. Reason: 244 of the current 767 tests exercise gateway modules that will no longer compile into `pareto-core`.

## Implementation status (2026-12-07)

Steps 1–6 of [`SPLIT_PLAN.md`](../../crates/pareto-core/SPLIT_PLAN.md) are
implemented in the working tree:

- `pareto-core` is the engine and has no dependency on `pareto-gateway`.
- `pareto-gateway` owns the HTTP host, access triad, auth, admin, TLS and
  startup.
- Engine schema: `1001`. Gateway legacy: `0001`–`0032`; gateway forward:
  `5001_access_triad`. Liria commercial: `2001`–`2011`.
- Suites: 407 core, 377 gateway, 227 liria; the full `just check` passes in
  pareto-ai, including 517 web tests.
- The access triad adds `pair` and `*`; `5001` rebuilds `grants` and resets its
  data.
- `listing` moved to the gateway instead of gaining
  `Engine::available_candidates`; `reports` stayed in core after the `users`
  email query moved in Step 2.

## Consequences

- The gateway applies `0001`–`0032`, `1001`+ and `5001`+; liria applies `1001`+ and `2001`+. A liria database contains none of the eight gateway tables, and its `sessions`, `api_keys` and `audit_log` are liria's own.
- After the first post-split release, a pre-split gateway binary refuses to start against an upgraded database (`VersionMissing(1001)` because it runs with `ignore_missing = false`). The upgrade is one-way; the data risk is zero because `1001` is a no-op there. The release notes must say so.
- The gateway schema and the engine schema differ in five `REFERENCES users` clauses. A user deletion nulls those stamps on the gateway only; liria must clear or tolerate them itself, and a future engine migration must not assume the foreign key exists.
- `ignore_missing` only suppresses `VersionMissing`. It does not make a renumbered liria database adoptable: `2001_init` would recreate `app_meta`. Liria is pre-production, so a development database is deleted and recreated; there is no production liria database to migrate.
- `usage_events`, `request_logs` and `usage_daily` are engine tables. Liria's panel reads the first two; `usage_daily` is a rollup it may leave unused, and a host that uses it must also run the rollup/prune job or accept unbounded growth.
- `chat` keeps `ChatFailure` with its HTTP status and stable code. Liria maps `access_denied` to its own `model_not_in_plan` at its HTTP edge instead of the engine carrying commercial codes.
- A model identity merge can orphan liria's `sellable_models.pareto_model_id`. `Engine::open_pool` returns a merge report so the host repoints its references in the same startup.
- The gateway crate gains `rust-embed`/`mime_guess` and owns the `embedded-ui` feature; `pareto-core` becomes buildable and testable without the Angular artifact, so only the gateway still needs `web/dist`.
- `pareto-core` keeps `axum` and `utoipa` because `ApiError`, `ChatFailure` and `ChatOutcome` are its public types. Removing them is a separate decision and is not required by this split.

## Rejected alternatives

- **Keep the gateway code in `pareto-core` and gate it behind a feature.** Rejected because the dependency edge would stay inverted: liria would compile route, session and TLS code it must not ship, and `pareto-gateway` would exist only as a thin `main`.
- **Let liria use the gateway's `users`, `sessions` and `api_keys` instead of its own.** Rejected because liria's `0002_accounts.sql` already defines `sessions` and `api_keys` with account-scoped columns and `audit_log` with `actor_account_id`; adopting the gateway's shape would drop accounts, plans and credits from the identity model that ADR 0006 records.
- **Prefix the engine's table names (`engine_users`, `engine_audit_log`) and keep every table in core.** Rejected because it would move engine data into a namespace nothing reads, and it does not solve the migration-version collision.
- **A custom migration runner with one `_sqlx_*_migrations` table per owner.** Rejected because sqlx 0.8.6 hardcodes `_sqlx_migrations` and reimplementing checksum verification, dirty-state detection and locking costs more than the disjoint ranges that already satisfy the requirement.
- **Edit `0005` to split the mixed migration.** Rejected because it changes an applied checksum; every existing gateway database would fail `VersionMismatch`. The squashed baseline absorbs the mix instead.
- **Keep `usage_events.user_id` as a foreign key on both schemas.** Rejected because liria has no `users` table and the foreign key would reject every engine insert.
- **Have `Quota::settle` commit separately after `chat` commits.** Rejected because liria's reservation/settlement acceptance requires one commit; a separate commit leaves a window with usage but no charge, or a charge with no usage.

## Open

- Whether liria runs the engine's `usage_daily` rollup or ignores the table. Both are valid with this split; the first needs a scheduler decision in liria.
- Whether the gateway keeps `0001`–`0032` compiled forever or one day squashes them into its own `5001` baseline. Squashing would change the checksum contract for existing gateway databases, so it needs its own ADR.
- The `PARETO_*` variable names for the engine block in liria are proposed here, not yet recorded in liria's README.
