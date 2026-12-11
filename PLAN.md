# PLAN — pareto-ai

Internal, self-hosted AI gateway: one OpenAI-compatible endpoint in front of
several providers, optimized for speed, low resource use, and stability. Price,
speed, and benchmark data drive a weighted, explainable model/provider choice
with fallback, per-user budgets, and admin oversight.

- Stack: Rust (axum) backend, Angular frontend, SQLite (WAL) storage.
- Research and decisions: [`docs/research/`](docs/research/README.md).
- Decisions D1–D27 are locked; D28–D80 are appended as the work lands, and an
  entry may amend an earlier one (the entry says which). See
  [docs/research/05-decisions.md](docs/research/05-decisions.md).
- Budget enforcement is **hard stop** (decided 2026-11-15).
- Execution: agent writes, human reviews each milestone.

## Status

| Milestone | State | Date |
| --- | --- | --- |
| M0 repository skeleton | **Done** (fmt, clippy `-D warnings`, tests, `/health`, Angular build all pass) — closed `520b60c` | 2026-11-15 |
| M0.1 embedded UI + OpenAPI | **Done** (single binary serves the Angular build; `/openapi.json`) — closed `2b57725` (api-only feature measured −455 KB at that commit; superseded 2026-11-16 — see [README](README.md)) | 2026-11-16 |
| M1 auth and audit | **Done** (backend + admin UI; two review rounds closed; 63 backend tests, 24 UI tests) — closed `a1f9c33` | 2026-11-16 |
| M2 providers, credentials, catalog | **Done** (backend + admin UI; security review + alignment pass closed; 129 backend tests, 81 UI tests) — closed `79dc371` | 2026-11-16 |
| M3 chat data plane | **Done** (deep review closed; 181 backend tests) — closed `9efd776`. Evidence is stub-based; live-provider verification and the 200-stream memory load test are pending (see the M3 acceptance block and [`docs/research/10-milestones.md`](docs/research/10-milestones.md)) | 2026-11-16 |
| M4 users, keys, money | **Done** (backend + UI + alignment; 245 backend tests, 144 UI tests) — closed `b1e58f0` (backend `30f95ec`) | 2026-11-16 |
| M5 routing | **Done** (backend deep review + UI alignment closed; 318 backend tests, 175 UI tests) — closed `d864224` (backend `03c0c3d`) | 2026-11-16 |

### Post-M5: console redesign and cost-aware routing

| Stage | State | Date |
| --- | --- | --- |
| Design system (D28-D30) | **Done**: tokens, light/dark themes, self-hosted fonts, 15 primitives, `/styleguide` | 2026-11-16 |
| Page redesign | **Done**: shell/nav groups, auth, merged Models, Providers with Load models, Access/Observability, Combos + preview; Offerings/Benchmarks/Sync pages retired | 2026-11-17 |
| Token-mix pricing (D34) | **Done**: profiles, mix price in overview + routing, combo override | 2026-11-17 |
| Rule combos + stickiness (D35) | **Done**: constraints over the catalog, session pinning, preview API | 2026-11-17 |
| Model discovery + overview API | **Done** | 2026-11-17 |
| Automatic benchmark sync (D33) | **Done**: Arena + BenchLM live, BenchmarkList implemented (fetch blocked from this host) | 2026-11-17 |
| SQLite performance (D36) | **Done**: WAL + `synchronous=NORMAL`, 22 → 17 statements, ~1.9k req/s at c1 | 2026-11-17 |
| Live provider verification | **Done**: OpenRouter discovery/prices/chat (`:free`), SailResearch discovery/chat, budgets/caps; findings fixed | 2026-11-17 |
| First tagged releases | **Done**: `v0.1.0`–`v0.1.3`; CI publishes the server binaries, desktop installers and AUR packages on a `v*` tag | 2026-11-18 |
| Operations surface (D50–D54, D56) | **Done**: breaker panel and upstream error details, provider presets with balance units, automatic TLS, password recovery, indented Sass | 2026-11-19 – 11-21 |
| Access and catalog rules (D59–D62, D73) | **Done**: keys inherit their owner's grants, a model-level kill switch, one visibility rule for `/v1/models`, the 200-message cap dropped for 32 MiB bodies | 2026-11-21 – 12-06 |
| Logs and combos (D64–D72) | **Done**: real target per row, ULIDs, lazy decision JSON, live SSE, capability and price-class filters, per-provider OpenRouter routes, connector expressions | 2026-11-27 – 12-04 |
| Engine split ([ADR 0008](docs/adr/0008-core-gateway-split.md)) | **Done**: `pareto-core` engine plus `pareto-gateway` host, migration ranges `0001`–`0032` / `1001`+ / `5001`+ | 2026-12-07 |
| Inbound surface and cost (D76–D80) | **Done**: Anthropic-compatible `/v1/messages`, global and personal aliases, provider-reported cost, spend per serving credential | 2026-12-09 – 12-11 |
| `v0.2.0` release | **Tagged**: upgrade actions in [docs/release-notes/v0.2.0.md](docs/release-notes/v0.2.0.md) | 2026-12-11 |

Environment note: this project's tests run offline by design (fixtures and a
scripted upstream). Local network conditions are dated notes in
[`docs/research/09-environment.md`](docs/research/09-environment.md), never
project rules.

## Non-goals (v1)

Public signup, email flows, SSO, non-OpenAI **provider** wire protocols (an
Anthropic-compatible inbound surface is in scope, D77), MCP/A2A, Electron,
MITM, compression, embeddings/images, i18n, multi-node deployment.

## Repository layout

```
pareto-ai/
  PLAN.md
  README.md
  docs/research/          research log (dated, sourced)
  crates/
    pareto-core/          Rust library: catalog, routing, chat, adapters, pricing
    pareto-gateway/       Rust binary: routes, auth, startup, migrations
  web/                    Angular app (static build embedded in the binary)
```

## Conventions

- Rust: `cargo fmt --check`, `cargo clippy -- -D warnings`, no `unwrap()` in
  request paths, explicit `Result`, typed errors per module.
- TypeScript: pnpm, strict mode, ESLint, Prettier, standalone components +
  signals.
- Task runner: `just` (`Justfile`) — `just check` is the gate.
- Commits: Conventional Commits, e.g. `feat(routing): weighted scoring`.
- Every decision that changes design is appended to `docs/research/`.
- Secrets never in code, logs, or `.env` committed to git.

---

## Milestone 0 — repository skeleton

Tasks:

1. `crates/pareto-gateway` cargo crate (workspace member) with axum, tokio, tower-http, tracing, sqlx (SQLite).
2. Config from env: `GATEWAY_LISTEN`, `GATEWAY_DATA_DIR`, `GATEWAY_MASTER_KEY`,
   `GATEWAY_TIMEZONE`, `RUST_LOG`.
3. Migrations directory wired through `sqlx::migrate!`; migration 001 creates
   `db_meta` and `settings`.
4. `GET /health` returning build info and DB status.
5. `web/` Angular app scaffolded (standalone, strict TS, signals), dev proxy to
   the backend, production build output target for embedding.
6. README with run instructions.

Acceptance:

- `cargo fmt --check && cargo clippy -- -D warnings && cargo test` pass.
- `curl /health` returns 200 with `db: ok`.
- `pnpm run build` produces `web/dist/` (written as `npm run build` at the
  time; the switch to pnpm is D21).
- Startup creates `data/gateway.db` on first run.

## Milestone 1 — auth and audit (P0)

Tasks:

1. `users` (admin role, Argon2id password hash), `sessions` (server-side,
   HttpOnly cookie, CSRF token), `audit_log`.
2. Login/logout routes, session middleware, `require_admin` guard.
3. Bootstrap: first run creates the admin from `GATEWAY_ADMIN_EMAIL` /
   `GATEWAY_ADMIN_PASSWORD` if no user exists. Forced password rotation moved
   to M4, where a password-change surface exists (review finding 7,
   2026-11-16).
4. Angular: login page, guarded admin shell, audit log view.

Acceptance:

- Wrong password is rate-limited and logged.
- Unauthenticated admin API calls return 401; CSRF-less mutations return 403.
- Every mutation writes one `audit_log` row.

## Milestone 2 — providers, credentials, catalog (P0)

Tasks:

1. Tables: `providers`, `provider_credentials` (AEAD-encrypted secret and
   custom headers, `balance_usd`, `balance_source='manual'`),
   `models`, `offerings`, `prices`.
2. Admin CRUD for provider + credential + manual model/offering with all
   parameters (modalities, context, max output) and custom headers.
3. OpenRouter import: `GET https://openrouter.ai/api/v1/models`, 24h cache,
   stale-if-error, provenance columns.
4. `GET /v1/models` listing offerings the caller may use.
5. Health check per credential (an OpenAI-compatible `/models` probe or a
   minimal completion), recorded on the credential.

Acceptance:

- Secrets are unreadable in the DB file and never returned by any API.
- OpenRouter import is idempotent and shows `source`/`fetched_at` in the UI.
- A manual offering with a manual price can be selected and priced.

## Milestone 3 — chat data plane (P0)

Tasks:

1. `POST /v1/chat/completions`: resolve model → offering(s), validate context
   and `max_tokens`, forward with per-offering headers, stream SSE back
   unbuffered.
2. Timeouts: connect, first byte, idle between chunks, total. Client disconnect
   aborts upstream.
3. Error taxonomy with mapped status codes and `request_id`.
4. `usage_events` written on completion (tokens, latency, TTFT, status,
   error class); `request_logs` metadata-only by default.
5. Deterministic single-candidate choice (no scoring yet).

Acceptance (evidence status reconciled 2026-11-16; the running record is
[`docs/research/10-milestones.md`](docs/research/10-milestones.md)):

Proven by tests against a scripted fake upstream that stalls, truncates, and
returns 429/500:

- Streaming works end-to-end against the fake upstream.
- A stalled stream is aborted at the configured timeout with a clean 504.
- Disconnecting the client frees the upstream connection within one second.

Pending — not yet proven:

- Streaming works against a real provider. Network-blocked in this environment
  ([docs/research/09-environment.md](docs/research/09-environment.md));
  tracked in `docs/research/10-milestones.md`.
- Memory stays flat under 200 concurrent streams. A load script against the
  stub upstream is in progress (2026-11-16); tracked in
  `docs/research/10-milestones.md`.

## Milestone 4 — users, keys, money (P1)

Tasks:

1. `api_keys` (prefix + SHA-256 hash, scopes, expiry, revocation), key auth on
   `/v1/*`, per-key RPM/TPM buckets.
2. `grants` model/offering/credential allow+deny for users and keys; admin
   screens for access control.
3. Pricing: input/output/cache/reasoning rates per offering; cost computed from
   reported usage, `estimated` vs `reported` delta recorded.
4. Budgets (day/week/month/total, USD) and token caps (per user per model) with
   **hard stop**: reservation at request start in one SQLite transaction,
   settlement after, reconciler for stale reservations.
5. Credential balance displayed; warn in v1, gate when `balance_source` changes.
6. Usage report for users; admin report for all users + redacted request log
   viewer.

Acceptance:

- Two concurrent requests cannot exceed a budget (proved by a test).
- After the cap is reached, the next request returns 402 with a clear body.
- Usage report reconciles with `usage_events` totals.

## Milestone 5 — routing (P2)

Tasks:

1. Passive telemetry per offering: TTFT, tokens/sec, p95, failure rate, EWMA
   windows (bounded, 200 samples).
2. Ordered-fallback combo with recorded decision JSON (candidates, scores,
   reason each lost).
3. Weighted scoring: price/speed/quality/reliability normalized per pool, user
   weights, presets (cheapest/fastest/balanced/best), deterministic tie-break.
4. Benchmark import (LMArena-style Elo) with `source`, `fetched_at`, `ci`.
5. Routing explanation view in the admin UI.

Acceptance:

- Same input always produces the same ordering.
- A breaker-open offering is excluded and the reason is visible.
- Weights changed by a user change the winner in a fixture-based test.

## Later (explicitly out of scope now)

User-defined price API extraction, prompt-cache affinity, request dedup,
compression with savings accounting, native Anthropic/Gemini provider protocols
(D77 adds the Anthropic-compatible inbound surface), multi-instance.

---

## Working order

M0 → M1 → M2 → M3 are sequential; M4 and M5 may interleave after M3.
No milestone is "done" until its acceptance block passes and the research log
records anything that changed a decision.
