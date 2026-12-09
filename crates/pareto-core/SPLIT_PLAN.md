# pareto-core split plan: engine, gateway, and one liria database

Status: implemented (Steps 1–6, 2026-12-07). Companion to
[`docs/adr/0008-core-gateway-split.md`](../../docs/adr/0008-core-gateway-split.md).

Implementation result: engine `1001`, gateway `0001`–`0032` + `5001`, liria
`2001`–`2011`; 407 core + 377 gateway + 227 liria tests. Deviations: `listing`
moved to the gateway; `reports` stayed in core; the access triad is a
`5001_access_triad` forward migration with `pair` and `*` grants.

Every claim below was read from the source at commit `25fabc6` with the
workspace conversion changes applied (the `crates/pareto-core` and
`crates/pareto-gateway` directories are untracked in this worktree).

## 1. Module ownership

`pareto-core` today is the whole gateway. The target is:

* `pareto-core` = engine: catalog, routing, upstream, chat pipeline, usage,
  provider pricing, provider events, credential secrets.
* `pareto-gateway` = HTTP transport, auth, admin, startup.
* `liria-console` (separate repository) = commercial control plane. It depends
  on `pareto-core` only, never on `pareto-gateway`.

Owner column: **engine** stays in `pareto-core`; **gateway** moves to
`crates/pareto-gateway`; **split** keeps a part in each; **shared** stays in
`pareto-core` because both hosts use it and it has no gateway-only dependency.

| module | owner | verified dependency note |
| --- | --- | --- |
| `access` | gateway | `grants` table; `Verdict`/`VerdictSource` are `pub(crate)` |
| `access_map` | gateway | admin graph; calls `chat::available_candidates` and `users::*` |
| `api_keys` | gateway | `api_keys` table; `KeyContext`, `KeyRateLimiter`, `KeyUsageStamps` |
| `auth` | gateway | `users`, `sessions`; extractors, CSRF, `Role` |
| `benchmark_sync` | engine | writes `audit_log` via `catalog::audit`; mentions `AppState` only in a doc comment and tests |
| `benchmarks` | engine | `benchmarks`, `model_quality_overrides` |
| `bootstrap` | gateway | creates the first admin in `users` |
| `breaker` | engine | in-memory registry, no SQL |
| `catalog` | engine | `providers`, `models`, `offerings`, `prices`; `identity` also writes `grants`/`token_caps` (see §1.2) |
| `chat` | engine | the pipeline; only production gateway deps are `Role`, `KeyContext`, `Grants` |
| `cli` | gateway | operator commands over `users` |
| `combos` | engine | `combo_models`, `combo_sticky_choices` |
| `config` | split | engine half = tz, master key, timeouts, body limit, breaker, mix, telemetry; gateway half = listen, data dir, TLS, cookies, trusted proxies, setup flags |
| `connectors` | engine | `provider_connectors`, `connector_runs`, `provider_events` |
| `db` | split | engine half = pragmas + engine migrator + repairs; gateway half = "legacy + engine" migrator wiring |
| `error` | shared | `ApiError`/`ErrorBody`; the engine's `ChatFailure::into_api_error` uses it |
| `events` | engine | `provider_events` outbox |
| `expression` | engine | connector field expressions, no SQL |
| `ip` | gateway | trusted-proxy parsing; `config` and `auth` are the only users |
| `listing` | engine | `GET /v1/models` data; takes `&dyn ModelAccess` instead of `Role` + `Grants` |
| `master_key` | engine | credential master key resolution; used by `secrets` and `setup` |
| `mix` | engine | `token_mix_profiles`, `settings` key `pricing` |
| `model_identity` | engine | pure identity rules, no SQL |
| `money` | split | engine half = `Cost`, `compute_cost`, `total_tokens`, `day_key`, `Period`, period math; gateway half = budgets, token caps, reservations, reconciler |
| `openapi` | gateway | aggregates every route handler |
| `password` | gateway | Argon2id/PBKDF2 helpers for accounts |
| `perf_bench` | gateway | test-only harness that drives the router |
| `presets` | engine | provider presets, no SQL of its own |
| `pricing` | engine | `prices`, `price_sync_runs`, `model_registry` |
| `probe` | engine | connector probes |
| `quota` | engine | `Quota` trait (#2/#8 seam) |
| `rate_card` | engine | `RateCard` trait; add `PriceRowCard` (moved from `pareto-gateway::provider_cost`) |
| `reports` | split | engine = `usage_daily` rollup, request-log queries, `LiveLogHub`; gateway = the `LEFT JOIN users` group-by-user query and `email` |
| `request_id` | gateway | HTTP middleware and header stamping |
| `routes` | gateway | every handler; `/v1/chat/completions` becomes a thin adapter over `Engine::chat` |
| `routing` | engine | weighted scoring, no SQL of its own |
| `secrets` | engine | `SecretBox` at-rest encryption |
| `setup` | gateway | first-run mode machine over `users` and `settings` |
| `static_files` | gateway | embedded Angular assets (`embedded-ui` feature moves with it) |
| `supervisor` | shared | tokio-only restart policy; both hosts supervise engine jobs (ADR 0001 rule: shared needs go to core) |
| `telemetry` | engine | `telemetry_snapshots`, `telemetry_attempts` |
| `test_support` | split | engine harness (`Engine` + stub upstream) in core; router/session harness in the gateway |
| `throttle` | gateway | `api_keys.last_used_at` / `sessions.last_seen_at` write throttles |
| `tls` | gateway | ACME, TLS store, HTTPS service |
| `ulid` | shared | monotonic ids used by both halves |
| `upstream` | engine | provider HTTP client, SSE, error detail |
| `usage` | engine | settled raw-usage record and `lookup` |
| `users` | gateway | `users` table |

### 1.1 Allowed dependency edges

```
liria-console ──► pareto-core
pareto-gateway ─► pareto-core
pareto-core  ──✗─► pareto-gateway, liria-console
```

Inside `pareto-core` the engine may use `shared` modules. No engine module may
name a gateway type in a `pub` signature. Concretely, after the split these
identifiers must not appear outside `#[cfg(test)]` code in `pareto-core`:
`auth::Role`, `api_keys::KeyContext`, `access::Grants`, `users::*`,
`AppState`, `Config`, `setup::*`, `routes::*`.

### 1.2 Engine modules that touch gateway tables today

These are the only cross-boundary reads/writes in production code (verified by
`rg` over `src`):

| site | gateway table | fix |
| --- | --- | --- |
| `chat.rs` `Grants::load` (2 call sites) | `grants` | `ModelAccess` per-request seam (§2.2) |
| `catalog/identity.rs` `merge_grants`, `merge_token_caps` | `grants`, `token_caps` | repoint only when the table exists (or behind `RepairTargets`); return the merge map |
| `catalog/mod.rs` `audit` → `auth::audit` | `audit_log`, `users` (subquery) | `AuditSink` via `Actor` (§2.4) |
| `catalog/identity.rs` repair audit | `audit_log` | same `AuditSink` |
| `reports.rs` group-by-user query | `users` (`LEFT JOIN ... u.email`) | move that query and `UsageGroup.email` to the gateway |
| `catalog`, `combos`, `mix`, `benchmarks`, `benchmark_sync`, `connectors`, `pricing` audit calls | `audit_log` | same `AuditSink` |

`chat` reads no `sessions` or `api_keys` row: the API key arrives as
`KeyContext` from the extractor. So the three tables the task names are already
isolated; only `grants` and `audit_log` need seams.

### 1.3 Order of the physical move

1. Replace `auth::TS_FMT` with `pareto_core::time::TS_FMT` and the audit writes
   with `AuditSink`. This removes every production edge from engine modules to
   `auth`.
2. Move gateway leaves with no engine dependents: `password`, `ip`, `throttle`,
   `request_id`, `static_files`, `tls`, `cli`, `bootstrap`.
3. Move `api_keys`, then `auth`, then `users`, then `setup`, then `access`,
   then `access_map`, then `perf_bench`.
4. Build `Engine` + `CallContext` and rewrite `chat::execute` (§2).
5. Move `routes` and `openapi` last; `routes/chat.rs` is the last handler to
   change because it builds the `CallContext`.

`chat` never moves: it is already engine code. What changes is its entry point.

## 2. Engine API for chat

### 2.1 What liria calls

```rust
// pareto-core::db
pub struct MergeReport { pub merged: Vec<(String, String)>, } // (duplicate id, keeper id)

/// Applies the caller's migrator, the documented pragmas, and the engine data
/// repairs; returns the pool plus the model-merge report.
pub async fn open_pool(
    path: &Path,
    migrator: &sqlx::migrate::Migrator,
    audit: &dyn AuditSink,
) -> Result<(SqlitePool, MergeReport), EngineError>;

// pareto-core::engine
pub struct EngineSeams {
    pub quota: Arc<dyn Quota>,
    pub audit: Arc<dyn AuditSink>,
}

pub struct Engine { /* pool, EngineConfig, SecretBox, UpstreamClient,
                       BreakerRegistry, TelemetryStore, MixProfileCache,
                       LiveLogHub, EngineSeams */ }

impl Engine {
    pub fn from_pool(pool: SqlitePool, config: EngineConfig, seams: EngineSeams) -> Engine;

    pub async fn chat(
        &self,
        ctx: &CallContext<'_>,
        body: bytes::Bytes,
    ) -> Result<ChatOutcome, ChatFailure>;

    pub async fn settled_usage(
        &self,
        request_id: &str,
    ) -> Result<Option<usage::Usage>, usage::UsageError>;

    /// The same candidate view `/v1/models` and the admin access map use.
    /// `AvailableCandidate` and `AvailableCredential` become `pub`.
    pub async fn available_candidates(
        &self,
        access: &dyn ModelAccess,
    ) -> Result<Vec<AvailableCandidate>, ChatFailure>;
}
```

Background jobs stay free functions the host spawns with `supervisor::supervise`
(`telemetry::spawn_telemetry_job`, `benchmark_sync::spawn_sync_job`,
`connectors::spawn_balance_job`, `connectors::spawn_catalog_job`,
`combos::spawn_prune_job`). They need no `Engine` handle, only the pool and the
secret box, which is how they are written today. `LiveLogHub` stays on the
engine because it is in-memory only; a host with no live-log UI simply never
subscribes to it.

### 2.2 Per-request context

```rust
pub struct CallContext<'a> {
    pub request_id: &'a str,               // server generated
    pub client_request_id: Option<&'a str>,
    pub subject_id: &'a str,               // budget owner: gateway user id, liria account id
    pub api_key_id: Option<&'a str>,       // gateway key id, liria key id
    pub started_at: String,                // engine timestamp format
    pub method: &'a str,
    pub path: &'a str,
    pub session_hint: Option<&'a str>,
    pub access: &'a dyn ModelAccess,       // loaded once per request
    pub throttle: Option<&'a dyn TokenThrottle>,
}

pub struct CandidateRef<'a> {
    pub model_id: &'a str,
    pub offering_id: &'a str,
    pub provider_id: &'a str,
    pub credential_id: Option<&'a str>,
}

pub trait ModelAccess: Send + Sync {
    fn allows(&self, candidate: &CandidateRef<'_>) -> bool;
    /// Human explanation for the admin access map; empty by default.
    fn reason(&self, _candidate: &CandidateRef<'_>) -> String { String::new() }
}

pub trait TokenThrottle: Send + Sync {
    /// Charges the TPM bucket after the quota reservation succeeded.
    fn charge_tokens(&self, tokens: i64) -> Result<(), std::time::Duration>;
}
```

`ModelAccess` carries `provider_id` because liria's plan maps
`sellable_models.allowed_providers` to providers, and the engine already has
the provider id on every candidate. Without it liria would need a second lookup
per candidate.

`ChatFailure` stays the engine's error type: it carries `StatusCode`, a stable
`code`, a message, and an optional `Retry-After`. The engine returns
`access_denied` when every candidate is denied; liria maps that to its
`model_not_in_plan` code at its HTTP edge. Changing the engine's code string
would change the gateway's public API, so the mapping belongs to the host.

### 2.3 RateCard and Quota

`Quota` already exists (#2/#8) and is the only money seam the engine needs. Two
changes are required:

1. **Settlement joins the engine transaction.** Today `chat::settle` opens one
   transaction and calls `money::settle_reservation` inside it. The trait method
   must take that transaction:

   ```rust
   async fn settle(
       &self,
       tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
       handle: &ReservationHandle,
       usage: Option<&Usage>,
       rates: &dyn RateCard,
   ) -> Result<QuotaSettlement, QuotaError>;
   ```

   The gateway's `ProviderCostQuota` drops its own `begin()` and calls
   `money::settle_reservation(tx, tz, input)` — byte-for-byte the current call.
   Liria's implementation writes `credit_reservations` and `credit_ledger` in
   that transaction, so one commit contains `usage_events` and the credit
   charge. Without this, liria's "exactly once" still works (keyed by
   `request_id`) but a crash between the two commits leaves usage without a
   charge or a charge without usage.

2. **The card passed to `settle` is provider cost.** The engine resolves the
   chosen offering's `prices` row and builds `rate_card::PriceRowCard` (moved
   from `pareto-gateway/src/provider_cost.rs`). `usage_events.cost_usd` is
   always provider cost, computed inside the engine. Liria's `settle` may use
   the card or ignore it and price from `sale_rate_versions`; either way the
   sale price never reaches `usage_events`.

`Quota::reserve` runs before dispatch, after the `ModelAccess` filter, exactly
where `money::open_reservation` sits today. `QuotaDenial` keeps its current
shape for the gateway; add one variant for host-specific refusals:

```rust
QuotaDenial::Refused { code: String, message: String, status: u16, retry_after: Option<u64> }
```

`chat` maps `BudgetExhausted`/`TokenCapExhausted`/`Refused` to `ChatFailure`
without changing the gateway's existing codes (`budget_exceeded`,
`token_cap_exceeded`). Liria returns `Refused` with `credit_exhausted`,
`window_exhausted`, or `model_not_in_plan`.

### 2.4 Audit

```rust
pub struct AuditEvent<'a> {
    pub actor_id: Option<&'a str>,
    pub action: &'a str,
    pub target_type: Option<&'a str>,
    pub target_id: Option<&'a str>,
    pub detail_json: Option<&'a str>,
    pub ip: Option<&'a str>,
}

#[async_trait]
pub trait AuditSink: Send + Sync {
    async fn record(
        &self,
        conn: &mut sqlx::SqliteConnection,
        event: &AuditEvent<'_>,
    ) -> Result<(), AuditError>;
}

#[derive(Debug, Clone, Copy)]
pub struct Actor<'a> {
    pub user_id: &'a str,
    pub ip: &'a str,
    pub audit: &'a dyn AuditSink,
}
```

`Actor` already is the parameter threaded through every engine mutation, so
adding one field changes only the construction sites (141 `Actor {` literals
today, 8 of them built from `catalog::Actor` in routes) and keeps every
function signature. `catalog::audit` becomes
`actor.audit.record(&mut *conn, &event)`.

`NullAudit` (no-op) exists for tests and for hosts that audit at their own
edge. The gateway's `SqliteAudit` keeps the current `audit_log` insert,
including the `insecure` flag derived from `users.is_placeholder`. Liria's sink
writes `catalog_audit_log`, in the engine's transaction, so a catalog mutation
and its audit row still commit together.

## 3. Table ownership

All 33 tables created by the 32 migrations, with the migration that creates
them and the later migrations that change them.

### 3.1 Engine tables (25)

| table | created | later shape changes |
| --- | --- | --- |
| `db_meta` | 0001 | — |
| `settings` | 0001 | — (gateway writes `setup.skipped`; engine writes `pricing`) |
| `providers` | 0003 | 0013, 0018 |
| `provider_credentials` | 0003 | 0015, 0032 |
| `models` | 0003 | 0020 |
| `offerings` | 0003 | 0028 (table rebuild) |
| `prices` | 0003 | 0012, 0015 (table rebuild) |
| `price_sync_runs` | 0003 | — |
| `usage_events` | 0004 | 0005, 0006, 0031, 1005 (+ index 0019) |
| `request_logs` | 0004 | 0017, 0021 (+ indexes 0025) |
| `usage_daily` | 0005 | 0006, 1004, 1005 |
| `combo_models` | 0007 | 0011, 0022, 0026, 0029, 0030 |
| `combo_sticky_choices` | 0011 | — |
| `benchmarks` | 0007 | 0009 |
| `model_quality_overrides` | 0007 | — |
| `telemetry_snapshots` | 0007 | — |
| `telemetry_attempts` | 0008 | 0017 |
| `benchmark_sync_runs` | 0009 | 0014 |
| `token_mix_profiles` | 0010 | — |
| `provider_connectors` | 0015 | — |
| `connector_runs` | 0015 | — |
| `breaker_trips` | 0017 | — |
| `model_registry` | 0019 | — |
| `offering_capabilities` | 0023 | 0024 (data backfill) |
| `provider_events` | 0032 | — |

`usage_daily` is engine-owned because it is a rollup of `usage_events` keyed by
`(day, subject, offering, credential)` with no gateway column. Liria may leave
it unused; `request_logs` and `usage_events` are what its panel reads.

### 3.2 Gateway auth/admin tables (8)

| table | created | later shape changes |
| --- | --- | --- |
| `users` | 0002 | 0005, 0016 |
| `sessions` | 0002 | — |
| `audit_log` | 0002 | 0016 |
| `api_keys` | 0005 | — |
| `grants` | 0005 | — |
| `budgets` | 0005 | — |
| `token_caps` | 0005 | — |
| `reservations` | 0005 | — |

### 3.3 Mixed historical migrations

No applied file is edited. The engine baseline (§4) squashes the final shape,
so the mixed content stays only in the frozen gateway files.

| migration | mix | handling |
| --- | --- | --- |
| `0004_usage.sql` | engine tables with `usage_events.user_id REFERENCES users` | baseline drops that FK (see §3.4) |
| `0003_provider_catalog.sql` | engine tables with `provider_credentials.balance_updated_by` and `prices.updated_by REFERENCES users` | baseline drops both FKs |
| `0005_access_money.sql` | creates 6 gateway tables **and** alters `usage_events` | baseline creates `usage_events` in its final shape; the 6 gateway tables are gateway-only |
| `0007_routing.sql` | engine tables with `model_quality_overrides.updated_by REFERENCES users` | baseline drops the FK |
| `0015_provider_connectors.sql` | rebuilds engine `prices` with a `users` FK | baseline keeps the rebuild result, drops the FK |
| `0016_local_operator.sql` | gateway only (`users`, `audit_log`) | never in the engine set |
| `0024`, `0027` | data backfill / `SELECT 1` placeholder | baseline carries the final state; the Rust repairs run at open |

`0005` is the only migration that would need splitting under a
"concatenate the 32 files" approach. A squashed baseline avoids that entirely.

### 3.4 The five schema divergences

Five engine-table columns reference `users` in the gateway schema. The engine
schema has them but without the foreign key, because liria has no `users` table:

1. `provider_credentials.balance_updated_by`
2. `prices.updated_by`
3. `usage_events.user_id`
4. `model_quality_overrides.updated_by`
5. `provider_connectors.updated_by`

Consequences to accept explicitly:

* The gateway still nulls these stamps when a user is deleted; liria must clear
  or tolerate them itself because no FK fires.
* The schema parity test (§6) must expect exactly these five differences.
* A future engine migration must not assume the FK exists.

## 4. Migration strategy

### 4.1 Ranges

| range | owner | applied by | content |
| --- | --- | --- | --- |
| `0001`–`0032` | gateway | gateway | frozen historical set; creates 33 tables |
| `1001`+ | engine | gateway and liria | `1001` = squashed engine baseline (25 tables, final shape); `1002`+ = forward engine changes |
| `2001`+ | liria | liria | liria's current `0001`–`0008`, renamed |
| `5001`+ | gateway | gateway | forward gateway-only changes (new `users`/`sessions`/admin columns) |

`5001`+ exists so that a post-split gateway change does not have to edit the
frozen files and does not collide with either other range.

### 4.2 How each host applies

* Gateway: `1–32 ∪ 1001+ ∪ 5001+`, with `set_ignore_missing(true)`.
  On an existing gateway database `1001` is a no-op because every DDL statement
  is `CREATE TABLE IF NOT EXISTS` / `CREATE INDEX IF NOT EXISTS` and `1–32`
  already built every table; the `db_meta` seed uses `ON CONFLICT DO NOTHING`.
  On a fresh gateway database `1–32` builds the schema and `1001` is again a
  no-op.
* Liria: `1001+ ∪ 2001+`, with `set_ignore_missing(true)`. It never includes
  `1–32` or `5001+`, so `users`, `sessions`, `api_keys`, `audit_log`, `grants`,
  `budgets`, `token_caps`, and `reservations` are never created there. Its
  `sessions`/`api_keys`/`audit_log` come from `2002`.

`ignore_missing` suppresses `MigrateError::VersionMissing` only. It does **not**
prevent a duplicate `CREATE TABLE`. It is safe here because each host's set is
superset-consistent; it is not a licence to point the gateway at a liria
database.

`sqlx::migrate!` sorts one directory by version, but a host that combines the
engine migrator with its own must sort the merged list itself, because
`Migrator::run` applies `migrations` in slice order. Core exposes

```rust
pub fn migrator_for_host(host: impl IntoIterator<Item = sqlx::migrate::Migration>)
    -> sqlx::migrate::Migrator;
```

which clones `ENGINE_MIGRATOR`, appends the host's migrations, sorts by version,
and sets `ignore_missing(true)`.

### 4.3 Building the baseline

`1001_engine_baseline.sql` is generated once, then frozen:

1. Migrate a scratch database through `1–32`.
2. Dump `SELECT sql FROM sqlite_master WHERE type IN ('table','index') AND name NOT LIKE 'sqlite_%'`.
3. Drop the 8 gateway tables and their indexes.
4. Remove the five `REFERENCES users (id) ...` clauses from §3.4.
5. Rewrite `CREATE TABLE` → `CREATE TABLE IF NOT EXISTS` and
   `CREATE INDEX`/`CREATE UNIQUE INDEX` → `... IF NOT EXISTS`.
6. Keep the `db_meta` seed row from `0001`.
7. Assert the result against §3.1 and §3.4 in the parity test.

After the first release the file is immutable. Any correction is a new
migration in `1002`+.

### 4.4 Version collisions

`_sqlx_migrations` is shared and hardcoded by sqlx 0.8.6
(`sqlx-core-0.8.6/src/migrate/migrator.rs`), so ranges are the only mechanism.
Two rules follow:

* Never leave a gap-free claim on a version another owner might use. The ranges
  above are disjoint, and a unit test asserts it (§6).
* A database that has applied `0001`–`0008` from liria's current set cannot be
  adopted by renumbering alone: `ignore_missing` lets the old rows stay, but
  `2001_init` would then recreate `app_meta` and fail. Liria is pre-production,
  so the documented path is "delete the development database and recreate it".
  There is no production liria database to migrate yet.

## 5. Config split

`EngineConfig` is constructed by the host; it is not parsed from the
environment, so the engine has no `GATEWAY_*` dependency.

| field | who reads it | today's env var |
| --- | --- | --- |
| `database_path` | engine | `GATEWAY_DATA_DIR` + fixed file name (gateway); `DATABASE_URL` (liria) |
| `data_dir` | engine (master key file) | `GATEWAY_DATA_DIR` |
| `master_key` | engine | `GATEWAY_MASTER_KEY` |
| `timezone` / `tz` | engine | `GATEWAY_TIMEZONE` |
| `max_body_bytes` | engine | `GATEWAY_MAX_BODY_BYTES` |
| `timeout_connect` | engine | `GATEWAY_TIMEOUT_CONNECT_MS` |
| `timeout_first_byte` | engine | `GATEWAY_TIMEOUT_FIRST_BYTE_MS` |
| `timeout_idle` | engine | `GATEWAY_TIMEOUT_IDLE_MS` |
| `timeout_total` | engine | `GATEWAY_TIMEOUT_TOTAL_MS` |
| `telemetry_refresh` | engine | `GATEWAY_TELEMETRY_REFRESH_MS` |
| `breaker_threshold` | engine | `GATEWAY_BREAKER_THRESHOLD` |
| `breaker_cooldown` | engine | `GATEWAY_BREAKER_COOLDOWN_MS` |
| `token_mix_profile` | engine | `GATEWAY_TOKEN_MIX_PROFILE` |
| `listen` | gateway | `GATEWAY_LISTEN` |
| `trusted_proxies` | gateway | `GATEWAY_TRUSTED_PROXY` |
| `insecure_cookies` | gateway | `GATEWAY_INSECURE_COOKIES` |
| `allow_public_no_auth` | gateway | `GATEWAY_ALLOW_PUBLIC_NO_AUTH` |
| `tls` (mode, domain, email, port, ACME directory, cert dir) | gateway | `GATEWAY_TLS`, `GATEWAY_PUBLIC_DOMAIN`, `GATEWAY_ACME_EMAIL`, `GATEWAY_HTTPS_PORT`, `GATEWAY_ACME_DIRECTORY` |
| admin bootstrap | gateway | `GATEWAY_ADMIN_EMAIL`, `GATEWAY_ADMIN_PASSWORD` |
| `database_url`, `public_base_url`, Telegram, `credit_conversion_constant`, `listen_addr` | liria | unchanged |

liria maps the engine block from `PARETO_*` names so one process does not carry
misleading `GATEWAY_*` variables:

`PARETO_DATA_DIR` (default: parent of the `DATABASE_URL` file),
`PARETO_MASTER_KEY`, `PARETO_TIMEZONE` (default `UTC`),
`PARETO_MAX_BODY_BYTES`, `PARETO_TIMEOUT_*_MS`, `PARETO_TELEMETRY_REFRESH_MS`,
`PARETO_BREAKER_*`, `PARETO_TOKEN_MIX_PROFILE`.

The timezone is the one value both sides must agree on: the engine's `day_key`
and liria's quota windows both bucket by local day. Both default to UTC; liria
passes `PARETO_TIMEZONE` to the engine and uses the same value for its windows.

## 6. Test and CI strategy

### 6.1 Existing suites

Verified at this commit:

```
cargo test -p pareto-core --offline --lib -- --list              -> 767 tests
cargo test -p pareto-gateway --no-default-features -- --list     ->   3 tests
```

The 767 are not all engine tests. Grouping the `--list` output by its first
path segment gives the split this plan implies:

| owner | tests |
| --- | --- |
| modules that move to gateway (`routes` 132, `auth` 19, `tls` 17, `access` 11, `setup` 10, `password` 9, `cli` 9, `users` 8, `bootstrap` 7, `api_keys` 6, `ip` 5, `throttle` 3, `perf_bench` 3, `request_id` 2) | 244 |
| mixed modules to divide (`money` 23, `config` 11, `reports` 9, `db` 3, `supervisor` 1) | 47 |
| modules that stay engine | 476 |

So the expected end state is roughly 500 engine tests and 290 gateway tests, and
the acceptance is "the union stays green with 770 tests", not "767 in core".
Step 0 records both counts and the per-module table; every step re-checks the
sum (moved tests only, never deleted).

Note: `cargo test` (workspace) needs `web/dist` because `pareto-gateway`'s
default feature embeds the UI. Local runs use
`cargo test -p pareto-core` and
`cargo test -p pareto-gateway --no-default-features`; CI already provides
`web/dist` from the `web` job.

### 6.2 New migration tests (in `pareto-core`)

| test | asserts |
| --- | --- |
| `engine_schema_applies_alone` | `1001` on a fresh file → exactly the 25 tables of §3.1; none of the 8 gateway tables; `_sqlx_migrations` has one row, version 1001 |
| `gateway_set_builds_the_full_schema` | `1–32 ∪ 1001` on a fresh file → 33 tables; `1001` applied once |
| `engine_baseline_is_a_noop_on_a_32_database` | build `1–32`, snapshot `sqlite_master`, run the new migrator, snapshot again → identical except the one `_sqlx_migrations` row |
| `engine_and_gateway_schemas_agree` | per engine table compare `pragma table_info` and index names; compare `pragma foreign_key_list` and expect exactly the five differences of §3.4 |
| `migration_ranges_are_disjoint` | parse every migration directory; assert `max(1..32) < min(engine)`, `max(engine) < min(liria)`, `max(engine) < min(gateway-forward)` |

### 6.3 Combined-database test (in liria's CI)

Liria's repository is the only place where both sets exist. A test there:

1. applies `pareto_core::ENGINE_MIGRATOR` + liria's `2001+` to a fresh file;
2. asserts `_sqlx_migrations` contains `1001..` and `2001..` and nothing in
   `1..32`;
3. asserts `pragma table_info('sessions')` has `account_id` and no `user_id`
   (liria's table, not the gateway's), and that `audit_log` has
   `actor_account_id`;
4. inserts one account, opens `Engine::from_pool`, runs a chat against a stub
   upstream, and asserts one `usage_events` row and one `credit_ledger` row with
   the same `request_id`;
5. runs the whole thing twice and asserts the second run is a migration no-op.

This is the acceptance for "liria's DB applies core + commercial with no
collision". The gateway side is covered by
`gateway_set_builds_the_full_schema`.

### 6.4 New engine tests

* `engine_chat_reads_no_gateway_table`: open `1001` only, provide fake
  `ModelAccess`/`Quota`/`TokenThrottle`, run one chat and one rejection; any
  SQL against `users`/`grants`/`audit_log`/`api_keys`/`sessions` fails the test
  because the tables do not exist.
* `quota_settles_inside_the_engine_transaction`: a quota whose `settle` writes
  a row and then the test forces a later statement in the same transaction to
  fail; both rows disappear.
* `model_merge_reports_the_repointed_ids`: merge two models, assert the
  `MergeReport` names duplicate → keeper, and that a host sink can repoint a
  mapping table.

## 7. Staged implementation sequence

Each step is one reviewable commit (or a small PR). "Green" means the full
workspace suite plus the checks named.

### Step 0 — baseline

Record suite counts and green state. No code change.

**Accept:** `cargo test -p pareto-core` green; `cargo test -p pareto-gateway --no-default-features` green; counts saved in the PR body.

### Step 1 — migration ranges (no behavior change)

* Add `migrations-engine/1001_engine_baseline.sql` (§4.3).
* Add `ENGINE_MIGRATOR` and `GATEWAY_MIGRATOR` (1–32 ∪ 1001) next to the
  existing `MIGRATOR`; keep `db::open` applying `GATEWAY_MIGRATOR` with
  `ignore_missing`.
* Update the two `db.rs` test assertions that pin the count
  (`assert_eq!(applied, 32, ...)` and `applied == MIGRATOR.migrations.len()`)
  to the 33-row gateway set.
* Add the §6.2 tests.

**Accept:** existing suite green; the five new migration tests pass; a fresh
gateway DB and an upgraded `1–32` DB have identical `sqlite_master`.

**Rollback:** revert the commit; no database has changed unless the new binary
ran at least once.

### Step 2 — remove engine→gateway table dependencies

* `AuditSink`, `Actor.audit`, `NullAudit`, gateway `SqliteAudit`.
* `time::TS_FMT`; delete `auth::TS_FMT`.
* `catalog/identity.rs` repoints gateway tables only when they exist and
  returns `MergeReport`.
* Move the `LEFT JOIN users` group-by query out of `reports`.

**Accept:** gateway suite green with `SqliteAudit`; new test that opens `1001`
only and runs `catalog::create_provider` + `repair_duplicate_models` with
`NullAudit` and no `users`/`audit_log` table.

### Step 3 — Engine, CallContext, chat seams

* `Engine`, `EngineConfig`, `db::open_pool`, `Engine::from_pool`, `CallContext`,
  `ModelAccess`, `TokenThrottle`.
* `Quota::settle` takes the transaction; `PriceRowCard` moves to core.
* `chat::execute(&Engine, &CallContext, Bytes)`.
* Gateway: `AppState { engine, ... }`, `GrantsAccess`, `KeyThrottle`,
  `routes/chat.rs` builds the context.

**Accept:** gateway suite green with no change to error codes, bodies, SSE
framing, or `usage_events`/`request_logs` columns; the chat and money tests
keep their assertions; new engine-side chat test passes.

### Step 4 — split the crate

* Move the gateway modules of §1 into `crates/pareto-gateway/src/`, with their
  tests, `Config`, and `AppState`.
* Split `test_support` into `pareto_core::test_support` (engine harness) and
  `pareto_gateway::test_support` (router/session harness).
* Split `money`, `reports`, `db` per §1.

**Accept:** the two suites are green and their counts sum to the Step 0 total
(because tests moved); `cargo tree -p pareto-core` shows no
`pareto-gateway`; `rg 'crate::(auth|users|api_keys|access|access_map|setup|routes)::' crates/pareto-core/src` is empty outside tests.

### Step 5 — config split and env mapping

`EngineConfig` construction, `PARETO_*` parsing for liria, updated
`.env.example` for both binaries.

**Accept:** `config` tests green; a startup smoke test with no environment
variables still uses the documented defaults.

### Step 6 — liria integration (in the liria repository)

* Add the `pareto-core` path dependency at the pinned tag, renumber
  `0001–0008` → `2001–2008`, build the combined migrator, implement `Quota`,
  `ModelAccess`, `RateCard` (sale rates), `AuditSink`, `TokenThrottle`.
* `POST /v1/chat/completions` in the console calls `Engine::chat`.

**Accept:** §6.3 combined-database test green; streamed request charged once;
client disconnect still settles; estimated usage flagged.

### Step 7 — documentation and release notes

Record the no-rollback point of Step 1, the five FK divergences, and the
`usage_daily` retention consequence.

**Accept:** the ADR and this plan match the code; release notes name the
database action.

## 8. Risks and rollback points

| risk | consequence | mitigation / rollback |
| --- | --- | --- |
| Rollback after `1001` is applied | a pre-Step-1 binary has `ignore_missing = false` and refuses to start with `VersionMissing(1001)` | treat Step 1 as a one-way release: back up, rehearse, document. Data risk is zero because `1001` is a no-op on a gateway DB |
| Baseline drifts from `1–32` | future engine migrations fail on one of the two schemas | frozen `1–32`; parity test compares both schemas per table; corrections only in `1002`+ |
| Five `users` FK divergences | liria keeps orphan `updated_by` stamps; a future migration assumes the FK | parity test enumerates them; ADR records them |
| Model identity merge orphans liria's `sellable_models.pareto_model_id` | a sellable model points at a deleted core model | `MergeReport` returned from `open_pool`; liria repoints in the same startup; test in Step 2 |
| `ignore_missing` mistaken for collision safety | a renumbered liria dev DB still fails on duplicate `CREATE TABLE` | documented: recreate liria databases; the test asserts the fresh path |
| `_sqlx_migrations` corruption from manual edits | both hosts fail or silently skip | append-only rule; existing SQLite runbook backup step |
| `Quota::settle` begins its own transaction | nested-transaction deadlock or split commit | signature takes `&mut Transaction`; Step 3 test forces a failure and asserts both rows roll back |
| Audit event skipped because a `NullAudit` was wired in production | silent loss of admin audit | `Actor` has no `Default`; `NullAudit` is only reachable in tests; the gateway constructs `SqliteAudit` in `main` |
| Two processes on one SQLite file | WAL writer contention, `SQLITE_BUSY` | one database is opened by one process; the gateway's database stays separate |
| `usage_daily`/`request_logs` grow without bound on liria | disk growth on a host that never prunes | liria runs the engine's rollup/prune job, or the tables are documented as bounded by retention config |
| Test count appears green because coverage moved or was deleted | lost regression coverage | Step 0 count, per-step sum check, `--list` diff in review |
| Env drift between `GATEWAY_*` and `PARETO_*` | a knob silently keeps its default in one host | one mapping table in the ADR; both `.env.example` files list every knob |

## 9. First implementation step

Step 1, first commit: add `crates/pareto-core/migrations-engine/1001_engine_baseline.sql`
plus the engine/gateway migrators and the five migration tests, with no change
to any handler or query.

Acceptance command set:

```bash
cargo test -p pareto-core --offline
cargo test -p pareto-gateway --no-default-features --offline
```

plus the new tests named in §6.2.
