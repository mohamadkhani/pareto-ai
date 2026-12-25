# Decisions, open questions, next actions

## How decisions are recorded

- One numbered entry per **hard-to-reverse** choice (schema, protocol, security,
  licensing, product shape). Ordinary implementation details do not need one.
- Numbering is append-only: **never renumber and never rewrite an accepted
  entry**. To change course, add a new entry and mark the old one
  `Superseded by Dnn` in its heading.
- Every entry has: **Decision**, **Why**, **Consequence** (what becomes harder
  or impossible), and links to the spec, review, or commit it came from. Add a
  date for anything that can age.
- The PR that implements a decision links its number; the code comment or spec
  that depends on it cites the number too.
- Research and evidence live beside it in dated pages under `docs/research/`;
  the decision only summarises and points.
- Open work is **not** a decision: it belongs in GitHub Issues, linked from
  [`docs/HANDOFF.md`](../HANDOFF.md).

## Decisions taken

### D1. Build a new service; do not fork OmniRoute

**Decision:** new Rust backend, new Angular UI, OmniRoute used as reference and
as a source of provider/pricing metadata only.

**Why:** the stated goals (speed, low resources, stability) conflict with
OmniRoute's 29k-file Next.js/Electron/MITM/compression surface. MIT allows a
fork, but a fork inherits the shape and the maintenance burden.

**Consequence:** slower start on provider breadth, faster start on correctness.

### D2. Internal team gateway first

**Decision:** admin-created accounts, no public signup, no email flow.

**Consequence:** password reset is an admin action; no email infrastructure,
verification tokens, or anti-abuse signup machinery in v1.

### D3. OpenAI-compatible providers only in v1

**Decision:** one wire format in, one wire format out. Provider differences are
declared as data (base URL, auth, headers, quirks flags).

**Consequence:** Anthropic/Gemini native protocols are out of scope until an
offering can only be reached natively.

**Amended by D77 (2026-12-09):** an Anthropic-compatible *client* surface is in
scope. The rule that providers are reached in one OpenAI wire format still
stands.

### D4. Price and quality are separate tables

**Decision:** `models` carry quality/benchmarks; `offerings` carry price, speed,
context, and reliability.

**Consequence:** the router can compare the same model across providers, and
reports can attribute spend per offering.

### D5. Measure speed ourselves; import quality

**Decision:** TTFT/TPS/failure rate from passive telemetry; Elo/benchmarks from
external sources with provenance.

**Consequence:** no dependency on a speed API, but no useful speed scores until
real traffic exists. Seed with a neutral score and a short warm-up.

### D6. Three combo strategies in v1

**Decision:** ordered fallback, weighted score, round-robin. Add cost-first as a
preset of weighted, not a separate engine.

**Consequence:** a small, testable routing core instead of a strategy zoo.

### D7. Reservations for budgets

**Decision:** estimate → reserve → settle, with a reconciler for stale rows.

**Consequence:** no check-then-spend race; slightly conservative enforcement.

### D8. Credential balance is a manual value in v1

**Decision:** operators set a manual balance on a credential; no provider API
sync yet. `balance_source` marks it as manual so a sync can be added later
without a schema change.

**Consequence:** balance is advisory (warn) in v1, becomes a hard gate when a
sync exists. See [07-scope-answers.md](07-scope-answers.md).

### D9. Organization limits apply on top of credential balance

**Decision:** per-user daily/weekly/monthly/total USD, per-user token caps, and a
cap on a single user's share of a credential's remaining credit.

**Consequence:** one employee cannot drain the shared pool; both gates are
checked at reservation time.

**Access-matrix note (2026-11-16, review nit):** `grants` are evaluated as
"allow-by-any, deny-by-any" across the model/offering/credential rows matching
the request; the subject verdict is `deny` if any matching row denies, `allow`
if any allows, else the owner-role default (admin allow, user deny). Effective
access = user verdict AND key verdict. **Amended by D59:** the AND applies only
when the key has its own grants; a key with no grant rows inherits its owner's
verdict.

### D10. Only OpenRouter has a built-in price sync

**Decision:** OpenRouter syncs price and catalog through its public API. Any
other provider, including SailResearch, is entered manually with a manually set
price per offering. A declarative "describe your price API" feature comes later.

**Consequence:** unknown price is stored as `null` and scored as unknown, never
as zero.

### D11. Body capture policy — for a not-yet-implemented opt-in feature

**Status (2026-11-16, `d864224`): policy only, not implemented.** Body capture
does not exist: `request_logs` is metadata-only (`0004_usage.sql` reserves
`has_request_body` for correlation). This entry is deliberately kept: it is the
retention decision that applies when the opt-in capture feature lands.

**Decision (when capture lands):** request/response bodies are captured only
when explicitly enabled, kept for 24h, stored as compressed files outside the
database.

**Consequence (when capture lands):** the database never holds megabyte blobs;
retention becomes a setting later.

### D12. SQLite as system of record

**Decision:** SQLite (WAL) as the single database for v1, with daily rollup
tables for reporting. PostgreSQL is the migration target for multi-instance
deployments; ClickHouse only later as an analytics sink for raw logs.

**Consequence:** one binary, no second service. Rejected MongoDB (no
multi-document transactions on a single node, no foreign keys) and SurrealDB
(stability risk conflicting with the goal).

Comparison, evidence, and migration triggers: [06-database-choice.md](06-database-choice.md).

### D13. sqlx over sea-orm; utoipa for the API surface

**Decision:** data access through `sqlx` with hand-written SQL and checked-in
migrations. `utoipa` documents the HTTP surface and serves `/openapi.json`.

**Why:** the workload is a reservation ledger and time-series rollups, where
the SQL is the design. An ORM adds a code-generation step and an abstraction
over exactly the transactions we must control. The local cache has both crates,
but `utoipa-axum` is not cached, so the OpenAPI document is assembled manually.

**Consequence:** schema changes are plain SQL in `server/migrations/`. Every
handler keeps a `#[utoipa::path]` attribute in sync with the route table.

### D14. One binary that serves the UI

**Decision:** the Angular build is embedded (`rust-embed`) and served by the
gateway; a `--no-default-features` build produces an api-only binary.

**Measured (2026-11-16, `d864224`, release with `lto = "thin"`, `strip`):**
18.85 MiB (19,765,096 B) with the UI, 18.15 MiB (19,033,768 B) without — the
embedded UI costs 714 KiB. The UI is cheap, so the single binary is the default
artifact. Superseded: the first measurement here (7.1 MB / 6.7 MB / −455 KB)
was true 2026-11-16 at `2b57725` (M0.1); the M1–M5 dependencies grew the binary
about 3x, not the UI.

**Consequence:** `just build` builds the UI first (pnpm), then the binary. The
build fails with a clear message when the Angular output is missing.

### D15. PBKDF2-HMAC-SHA256 for passwords until Argon2 is available

**Decision:** password hashing uses PBKDF2-HMAC-SHA256, 600k iterations,
16-byte random salt, encoded as `pbkdf2$sha256$600000$<salt>$<hash>`.

**Why:** `argon2`, `password-hash`, `bcrypt`, and `scrypt` are not in the local
cargo cache and crates.io is unreachable (see
[09-environment.md](09-environment.md)). PBKDF2 from the cached `pbkdf2`,
`hmac`, and `sha2` crates is the standard-compliant option available.

**Consequence:** revisit when crates.io is reachable and migrate to Argon2id;
the stored format carries the algorithm id, so a re-hash on next login is a
clean migration.

### D16. AES-256-GCM via `ring` for credential encryption

**Decision:** provider secrets are encrypted with AES-256-GCM from the cached
`ring` crate, key from `GATEWAY_MASTER_KEY` (32 bytes, base64url or hex),
stored as `v1:<nonce>:<ciphertext>` with the row id as associated data.

**Why:** `aes-gcm`, `chacha20poly1305`, and `aead` are not in the local cache
([09-environment.md](09-environment.md)); `ring` is cached and battle-tested.

**Consequence:** startup fails when `GATEWAY_MASTER_KEY` is missing, so
credentials can never be written unencrypted.

### D17. Credential header values are encrypted like the secret

**Decision:** custom header values (credential and offering `headers_json`) are
sealed with the same AES-256-GCM `SecretBox`, AAD = row id. Header _names_ stay
plain so lists and audit rows can show them.

**Why:** review finding M1 (2026-11-16,
[../reviews/2026-11-16-m2-backend.md](../reviews/2026-11-16-m2-backend.md)):
`X-API-Key`-style headers are credential-equivalent material; storing them in
plaintext next to an AEAD-sealed bearer secret contradicted `AGENTS.md` and
D16's threat model (leaked DB file or backup).

**Consequence:** `headers_json` becomes a sealed envelope; the UI already treats
values as write-only (names only in responses), so no API change.

### D18. Sync overwrites synced fields; admins correct prices, not parameters

**Decision:** OpenRouter sync refreshes `context_length`, `max_output_tokens`,
modalities and capabilities on every run; only prices have a `manual` override
that sync never touches. Correcting a synced _parameter_ by hand is not
supported in M2 and is an explicit follow-up (needs a "manually edited" marker).

**Consequence:** recorded per review minor 5 (2026-11-16); operators must not
rely on hand-edited synced parameters surviving a sync.

### D19. Price sync run rows are pruned

**Decision:** `price_sync_runs.detail_json` keeps raw prices only for changed or
skipped models; rows older than 30 runs are deleted. (Review minor 6: unpruned
detail grows ~25-35 MB/year at daily syncs.)

### D20. PATCH semantics: null means "keep"

**Decision:** PATCH requests treat `null`/omitted fields as "leave unchanged";
clearing a nullable column back to "unknown" is not supported in M2 (an
all-null patch is `400`). Blank `secret` on a credential PATCH is `400`, not
"keep" (alignment finding B2, 2026-11-16) — the UI omits the field instead.

**Consequence:** recorded as a known API limitation (alignment finding B1);
supporting explicit clearing needs `Option<Option<T>>` inputs and is a
follow-up. Silent dropping of `provider_id`/`model_id` on offering PATCH
becomes an explicit `400` (finding B3).

### D21. pnpm for JavaScript tooling; `just` as the task runner

**Decision:** `web/` is managed with pnpm (lockfile `pnpm-lock.yaml`), and the
`Justfile` is the single entry point for builds and checks.

**Why:** user preference (2026-11-16) — the Angular scaffold had defaulted to
npm and was corrected. Also recorded in
[11-user-preferences.md](11-user-preferences.md).

**Consequence:** `scripts/check.sh`/`scripts/build.sh` were kept briefly as
thin `exec just ...` wrappers for in-flight callers and **removed on
2026-11-16** once none remained (the milestone log's historical entries still
name the old path).

### D22. Subset-aware pricing for OpenAI-style usage

**Decision:** in OpenAI-compatible `usage` payloads, `reasoning_tokens` is a
subset of `completion_tokens` and `cache_read_tokens` a subset of
`prompt_tokens`. Cost therefore bills the **non-overlapping** parts:

```
(input - cache_read) * input_per_m  +  cache_read * cache_read_per_m
(output - reasoning) * output_per_m +  reasoning * reasoning_per_m
```

clamped at zero per component; missing price components contribute 0 and flag
the row `priced=0` as before.

**Why:** review M3 finding (2026-11-16,
[../reviews/2026-11-16-m4-money-access.md](../reviews/2026-11-16-m4-money-access.md)):
the spec's five-term sum double-billed overlapping tokens and falsely flagged
rows when `reasoning_per_m` was NULL.

**Consequence:** `m4-access-money.md`'s cost formula is amended; providers that
report components **separately** (e.g. Anthropic cache creation) need a
normalization step when their wire format is supported (M-later).

### D23. Admin password reset revokes API keys

**Decision:** a user changing their own password keeps their API keys; an
**admin password reset** revokes all of that user's API keys and sessions.

**Why:** review M5 finding (2026-11-16): forced rotation existed only for
sessions, so an account rotated for suspected compromise kept full `/v1`
access through old keys.

### D24. Presets are pure single-component orders

**Decision:** `cheapest` = price order, `fastest` = speed order, `best` =
quality order — with **no penalties applied**; penalties exist only in
`weighted`/`balanced`. Health is enforced by the _filters_ (breaker, cooldown,
capability, budget) that run before any ordering.

**Why:** review M3 (2026-11-16,
[../reviews/2026-11-16-m5-routing.md](../reviews/2026-11-16-m5-routing.md)):
penalties were applied under every preset, so `cheapest` could pick a more
expensive offering — the documented contract was not guaranteed. A user who
explicitly asks for "cheapest" should get price order among _eligible_
candidates; health concerns are what the filters and the breaker are for.

**Consequence:** tests pin the pure orders and the filter boundary.

### D25. Quality lives on the benchmark scale; overrides are scale-checked

**Decision:** quality scores (benchmarks and `model_quality_overrides`) live on
one scale — the source's native Elo-like scale. `set_override` validates the
value against the imported benchmark range when benchmarks exist (a likely
scale error is rejected with a clear message), and tests use Elo-scale
fixtures consistently.

**Why:** review M4: an override entered as `0.99` against Elo values
(1351-1433) silently ranked last after min-max normalization.

### D26. Per-attempt telemetry; quota classes belong to the credential

**Decision:** every classified attempt persists a telemetry sample (attempt
outcome, latency, tokens) — a failed attempt rescued by failover must still
teach the router about the failing offering. `upstream_quota` (402) and
`upstream_rate_limited` (429) are attributed to the **credential**, not the
offering.

**Why:** review M5: the reliability component was blind to failover-recovered
failures and punished offerings behind frequently-limited credentials.

### D27. Telemetry warm-up: shrink toward 0.5 by sample count

**Decision:** a metric with fewer than 10 samples in its window is shrunk
toward the neutral 0.5 by `n / (n + 10)`; fully trusted at 10+ samples. This
implements the "short warm-up" D5 promised and stops one lucky sample from
defining an offering's speed and reliability.

**Consequence:** explanation text marks shrunk metrics like imputed ones.

### D28. Own UI primitives instead of a component library

**Decision:** the admin console uses a small in-repo design system
(`web/src/app/ui/`): design tokens plus ~12 primitives (button, icon-button,
field, input, textarea, select, switch, badge, card, table wrapper, dialog,
banner, tabs, empty-state), documented on a `/styleguide` route. No Angular
Material, no CDK, no third-party component library.

**Why:** the UI adds ~714 KiB to the single binary; a library adds its own
runtime and an opinionated theme. The console is form/table shaped, so a small
primitive set covers almost everything, and the design stays under our control.

**Consequence:** pages may not restyle primitives — only tokens and variants.
Every new primitive or state appears on `/styleguide` first. Use the native
`<dialog>` element for modals (focus trap and ESC for free).

### D29. Fonts: Exo 2 for display, Inter for body, JetBrains Mono for data

**Decision:** self-hosted woff2 via `@fontsource-variable` packages, latin
subset only. Exo 2 → brand/headings/nav/buttons; Inter → body and tables;
JetBrains Mono → identifiers, keys, JSON, logs. All behind tokens
(`--font-display`, `--font-body`, `--font-mono`) so a future Persian locale can
swap the body font (Exo 2 and Inter have no Arabic script; Vazirmatn is the
likely replacement, as OmniRoute used).

**Why:** user preference (2026-11-16). Exo 2's wide geometric letterforms are
hard to read in dense 13-14px tables; Inter is built for UI text.

### D30. Light and dark themes from one token set

**Decision:** one semantic token set with `html[data-theme="light|dark"]`
values, defaulting to the system preference, persisted in `localStorage`, with
a toggle in the shell. Components only reference tokens.

**Why:** admin consoles are used for long sessions; the cost is low once tokens
exist, and it forces the token discipline D28 needs.

### D31. Models is one page; providers load their own models

**Decision (user, 2026-11-16):**

- The admin console merges models, prices and quality into a single **Models**
  page. The Offerings and Benchmarks pages disappear; price sync and benchmark
  sync become toolbar actions with last-run status.
- The main table shows only important fields (model, provider, context, input/
  output/cache price, quality, status). Everything else opens in a detail
  dialog/expansion.
- A provider filter switches between per-provider rows and, with no filter, one
  row per model with **average and minimum price across providers** plus the
  model-level quality score.
- **Providers** get a "Load models" action: discover `GET {base_url}/models`
  with a credential (dry-run preview, idempotent upsert, never overwriting
  manual overrides).

**Benchmark sources** (network-tested 2026-11-16 from this host):

| Source                       | Endpoint                                                                   | Reachable        | License                          |
| ---------------------------- | -------------------------------------------------------------------------- | ---------------- | -------------------------------- |
| Arena (WebDev)               | `datasets-server.huggingface.co/rows?...lmarena-ai/leaderboard-dataset...` | yes (slow, ~20s) | CC BY 4.0 — attribution required |
| BenchmarkList capability     | `benchmarklist.com/directory-data/models.json`                             | yes (~11 MB)     | check before shipping; attribute |
| BenchLM                      | `benchlm.ai/_next/data/{build_id}/models.json`                             | yes              | check; brittle (build id)        |
| OpenRouter prices/benchmarks | `openrouter.ai/api/...`                                                    | **blocked**      | stays fixture-tested             |

`llm-leaders` (a local reference checkout outside this repository) is
**GPL-3.0**: use its README for the API contracts and matching ideas only —
reimplement independently, never copy its code into this project.

### D32. License: MIT

**Decision (user, 2026-11-16):** the project is licensed **MIT** — `LICENSE`
with the standard text, `license = "MIT"` in `server/Cargo.toml` and
`web/package.json`, third-party notices in `THIRD_PARTY_NOTICES.md`.

**Why:** after comparing MIT and Apache-2.0 directly (patent grant, NOTICE and
state-change duties, GPLv2 compatibility, simplicity), the user chose MIT:
simplest, most widely accepted, compatible with GPLv2 and GPLv3, and the
project can be relicensed later while a single copyright holder controls it.
Apache-2.0's explicit patent grant was not needed for an internal tool.

**Consequences:** fonts (OFL) and LMArena data (CC BY 4.0) keep their own
notices; a `cargo-deny` audit is still pending because crates.io is
unreachable.

### D33. Only Elo-scale quality drives routing; other scales are display-only

**Decision:** benchmark rows carry a `scale` (`elo`, `capability`, `percent`).
Only `scale = 'elo'` rows feed `quality_for_models` and override validation;
capability/percentage rows are stored with provenance, shown in the UI, and
explicitly labelled display-only until a calibration decision is made.

**Why:** mixing scales silently ranks a "0.87 capability" against an Elo 1400
(the M5 review's M4 finding). Calibrating one onto the other is a modelling
decision, not an implementation detail.

**Consequences:** with OpenRouter benchmarks blocked and BenchmarkList currently
publishing no capability scores, routing quality comes from **Arena (Elo)** and
manual overrides; BenchLM percentages are informational. Follow-up: confirm
BenchmarkList's current shape (it changed on 2026-11-16) or drop the source.

### D34. Mix price is the routing price metric; billing stays component-based

**Decision (user, 2026-11-16):** add token-mix profiles and a derived
**mix price** = blended $/M at the profile's token shares. Used as the price
component in routing and shown in the Models page; **never** used for billing
(`usage_events.cost_usd` keeps component pricing per D22).

Built-in presets (research: [12-token-mix.md](12-token-mix.md)):

| Preset                 | input | output | cache read | Use                                     |
| ---------------------- | ----: | -----: | ---------: | --------------------------------------- |
| `code-agent` (default) |   8.1 |    0.4 |       91.5 | long agent sessions with warm cache     |
| `code-agent-nocache`   |  99.6 |    0.4 |          0 | same work when prefixes do not survive  |
| `chat`                 |  74.0 |   26.0 |          0 | short assistants, one-shot tasks        |
| `long-context`         |  97.0 |    3.0 |          0 | document analysis / batch summarisation |

Rules:

- A provider without cache pricing bills the cached share at the **input**
  price (never drops it) — otherwise it looks ~5x cheaper than its bill.
- `cache_write` and `reasoning` shares are part of the profile schema but 0 by
  default; when a price exists for them they are blended in (they fall outside
  the research's three-component model).
- The mix is a **client property**: re-picking an offering every turn silently
  turns `code-agent` into `code-agent-nocache` (5x price difference on the
  reference model). Session/cache affinity therefore matters more once mix
  pricing drives routing.
- Calibration follow-up: derive the deployment's measured mix from our own
  `usage_events` and offer it as a preset.

### D35. Rule-based combos: constraints over the whole catalog

**Decision (user, 2026-11-16):** a combo may use **pool = all models** instead of
an explicit member list. The pool is every eligible offering that satisfies the
combo's constraints — `min_quality` (score) and/or `max_mix_price_per_m`
(mix price under the combo's profile) — then ordered by the **same weighted
score** as `weighted` combos (price/speed/quality/reliability + penalties).

Rules:

- At least one constraint is required (an unconstrained "everything" combo is
  almost always a mistake); a constraint set to null is "not constrained".
- An offering with an **unknown** mix price is excluded when
  `max_mix_price_per_m` is set — an unverifiable price must not pass a price
  cap. It is shown in the preview as `excluded: unpriced`.
- Boundaries are inclusive (`>= min_quality`, `<= max price`); the score used is
  the same resolved quality as routing (override > Elo benchmark > default).
- Strategy for pool combos is `weighted` (ordered/round-robin need an explicit
  list by definition); document the restriction in the API error.
- The pool is resolved per request (after grants/budget/breaker filters), so
  access control and budgets still apply.
- A **preview** endpoint returns the ranked candidates and the exclusions with
  one-line reasons, computed by the _same_ engine the runtime uses — the UI's
  "which models this combo prioritizes" view must never drift from reality.

**Why:** the user wants a combo like "best value coding models, quality >= X,
mix price <= $Y/M", ordered by their weights, without maintaining a list. The
preview makes the rule auditable before the operator saves it.

### Stickiness (same decision, added 2026-11-16)

A combo may pin its chosen offering per **session** so prompt caching survives
across turns (research: per-turn re-picking turns `code-agent` into
`code-agent-nocache`, up to ~5x cost).

- Config: `stickiness {enabled, ttl_seconds (default 1800), key_source:
"header"|"auto"}`; when enabled the combo keeps the choice keyed by
  `X-Session-Id` when present, otherwise by a stable hash of
  `(user or api key, system prompt + first user message)`.
- State: `combo_sticky_choices(combo_id, session_key, offering_id, chosen_at,
expires_at)` with `(combo_id, session_key)` as the key and TTL pruning.
- On each request: a valid pin is used only if the offering is still eligible
  (enabled, access, budget, breaker); otherwise the pool is re-scored and the
  pin is replaced. A failed pinned attempt may fail over, and the pin then moves
  to the offering that served the request.
- Visible in `decision_json` (`sticky: {enabled, key_source, pinned, age_s,
replaced_why}`) and in the combo preview (the current pin per example key).
- Applies to both combo pools; it is a no-op for `ordered` when the pinned
  member is still first.

### D36. SQLite runs WAL + `synchronous=NORMAL`

**Decision:** the pool sets `journal_mode=WAL` and `synchronous=NORMAL` (it had
silently defaulted to `FULL`). Measured on 2026-11-16
([13-performance.md](13-performance.md)): p50 2.09 ms → 0.93 ms and ~454 → ~959
req/s at concurrency 1; settle p50 0.742 → 0.304 ms; 200 concurrent writers
~2.1k settlements/s; WAL plateaus ~4.1 MiB over 50k settlements.

**Trade-off:** NORMAL survives a process crash; a **machine power loss** can
lose the newest usage commits (billing under-counts), never corruption and never
a double charge (settlement is idempotent). Accepted for an internal gateway;
flip the one line back to `FULL` (~2.2x slower) if that changes.

**Why SQLite is not our bottleneck:** 22 statements / 8 writes / 3 transactions
per request, and the practical ceiling is ~700 req/s against a documented load
of ~0.17 req/s — far from the Postgres triggers. The remaining cost is the
three write transactions, not the engine. OmniRoute's slowness is not evidence
against SQLite here: it runs the data plane inside Next.js with synchronous
SQLite on the hot path.

**Follow-ups (measured, ranked):** cache mix-profile resolution (3 SELECTs per
request), stop reading the price twice, batch `last_used_at`, resolve candidate
credentials in one query.

### D37. A published variable price is unknown, never a number

**Decision (2026-11-17, live finding):** OpenRouter publishes
`pricing.prompt`/`pricing.completion` as the string `"-1"` for models whose
price it cannot state (`openrouter/auto`, `nvidia/switchyard`, six more live
ids). `-1` is a **sentinel**, not USD per token.

- The sync maps every negative component to `NULL` and sets
  `prices.variable_price = 1`; `-1` never reaches a price column, an
  aggregate, the mix blend, or the routing price score. `0012_variable_price`
  repairs rows written before the fix (the live DB held `-$1,000,000/M` and
  ranked those models cheapest).
- An all-variable offering is unpriced: routing imputes the neutral 0.5 price
  score and marks it `imputed`; a combo price cap excludes it (`unpriced`),
  never passes it. A partial sentinel keeps the components that are real
  numbers.
- The UI shows a `variable` badge with a tooltip instead of a number, and
  sortable columns keep missing prices last in both directions, so a variable
  price can never appear at the cheap end.
- A manual price clears the flag: the operator has stated a number.

**Rejected:** storing `-1` as a very small price (it ranked cheapest); storing
0 (unknown is never 0, D10); dropping the model (it is routable, just not
price-comparable).

### D38. A benchmark row attaches to every model of its normalized identity

**Decision (2026-11-18, live matching finding):** a published benchmark score
is **model-level**, so one source entry must attach to every catalog model that
denotes the same model. Live data proves the need: BenchLM/Arena publish
`deepseek-v4.1-flash`, the catalog holds both
`deepseek-ai/DeepSeek-V4.1-Flash-1017` (SailResearch) and
`deepseek/deepseek-v4.1-flash` (OpenRouter), and the old exact-first matcher
could not bridge them: a four-digit build suffix (`-1017`) was not stripped,
and even when two spellings normalized alike the old matcher reported
`ambiguous` instead of attaching the score to both.

- Matching normalizes to a **tail id** (lower case, punctuation collapsed, path
  vendor dropped), then to an **identity**: trailing tier markers
  (`-latest`, `-preview`, `-thinking`, `-nothinking`, `-xhigh|high|medium|low`),
  date/build stamps (`-1017`, `-0731`, `-20250807`, `-2025-08-07`) and a leading
  hyphenated vendor token are removed. Vendor spellings are aligned for
  matching only (`deepseek-ai`↔`deepseek`, `z-ai`↔`zai-org`, `x-ai`↔`xai`,
  `moonshotai`↔`moonshot`, `google-ai`↔`google`); stored names are never
  rewritten. `:free`/`:batch` remain distinct offerings.
- A hint resolves, in order, to: the exact full id; every model sharing its
  identity; every model sharing its vendor-stripped identity; or — only when
  exactly one distinct identity is a hyphen-boundary suffix — that identity.
  Several distinct candidates are `ambiguous` and are never written.
- Consequences, accepted deliberately: two providers of one model both get the
  row (`benchmarks` keeps `UNIQUE(model_id, source, category)`, so this is one
  row per model); two date-stamped variants of one name share the row; the
  counts distinguish `matched_models` from `matched_hints`.
- A generic tail (`flash`, `pro`, `auto`, `mini`, …) is skipped unless a full id
  matches exactly, so a benchmark row named `flash` cannot land on whichever
  model happens to carry that word.
- Rejected: preferring the OpenRouter variant (the score is not provider
  specific); picking the "best" of several candidates (a guess); matching
  `:free` rows onto the paid model (they are separate offerings).

### D39. Argon2id passwords, hashed off the async runtime

**Decision (2026-11-17):** new password hashes are Argon2id with `m = 64 MiB`,
`t = 3`, `p = 4`, stored as the standard PHC string
(`$argon2id$v=19$m=65536,t=3,p=4$...`). PBKDF2 rows from D15 are still
verified, and a successful login re-hashes them with Argon2id
(`password::needs_rehash`). Every derivation on a request path runs in
`tokio::task::spawn_blocking`.

**Why:** D15's revisit clause fired — crates.io is reachable, and Argon2id is
the memory-hard standard. Measured on this machine (release): Argon2id hash
111.9 ms vs PBKDF2 600k at 317.9 ms, and end-to-end login 112.7 ms vs 328 ms
([13-performance.md](13-performance.md#13-password-hashing-and-login-latency-d39-2026-11-17)).
Unoptimized, Argon2id is ~2 s per hash, which is why the runtime must not be
blocked; a test pins that a slow hash leaves a concurrent request responsive.

**Consequence:** the stored format carries the algorithm id, so both formats
coexist without a migration; the one-time PBKDF2 upgrade costs ~428 ms on the
next login. Parameters live in `password::Argon2Cost`; changing them flags
every row for transparent rehash on login. `GATEWAY_PASSWORD_ITERATIONS` was
not added: the Argon2 path is already below the 150 ms target.

### D40. Zero-configuration start; setup / unprotected / protected

**Decision (2026-11-17):** with no environment at all the gateway listens on
`127.0.0.1:8081`, uses `./data`, generates a credential master key on first
start (`<data>/master.key`, mode `0600`, reused; `GATEWAY_MASTER_KEY` still
wins), and starts in **setup** mode instead of failing. The mode machine:

| Mode          | Condition                            | Behaviour                                                               |
| ------------- | ------------------------------------ | ----------------------------------------------------------------------- |
| `setup`       | no user, no recorded skip            | only `/health`, `/openapi.json`, `/api/setup/*`, and `/api/auth/*`      |
| `unprotected` | no user, skip recorded in `settings` | `/api/*` and `/v1/*` act as a trusted local operator; sessions stay off |
| `protected`   | at least one user                    | the normal session + CSRF rules                                         |

`GATEWAY_ADMIN_EMAIL` + `GATEWAY_ADMIN_PASSWORD` remain a non-interactive
shortcut; half a configuration fails startup. The wizard's first admin is
role admin with `must_change_password = false` (the operator chose it).

**Exposure rule:** a non-loopback bind while in `setup` or `unprotected`
refuses to start, naming `GATEWAY_ALLOW_PUBLIC_NO_AUTH=1` as the override; with
the flag it starts and the console shows a persistent red banner. Loopback
peers and desktop-wrapper origins (`tauri://localhost`,
`https://tauri.localhost`, `wails://...`) count as local for the wizard and the
banner. Setup mutations (`/api/setup/admin`, `/api/setup/skip`) are loopback
(or wrapper) only; `/api/setup/status` is readable from anywhere because the
console needs it to render the warning.

**Why:** the user asked that `just dev` work with no preparation, and that an
accidental network exposure be loud rather than silent. Refusing the start is
the only way to guarantee no route is reachable without a password before the
operator has made a decision.

**Consequence:** skipping is recorded in `settings` (`setup.skipped`) so a
restart does not silently re-open the wizard. With the override flag the
wizard is still loopback-only, so a remote operator finishes setup locally or
with the `GATEWAY_ADMIN_*` shortcut. Setup mutations also require a same-origin
(or absent) `Origin`, because a browser can reach a loopback gateway from any
page; they are not CSRF-guarded (no session exists yet). TLS was a separate
task at the time; D54 now adds automatic certificates for a public domain, and
the status reports the full `tls` shape.

### D41. Provider price mapping is user-authored; no mapping means unpriced

**Decision (user, 2026-11-18):** prices found in a provider's `GET /models`
payload are ingested only through an explicit, per-provider **mapping** the
operator writes (or a template they pick). Without a mapping the provider's
models stay **unpriced** — we never guess a shape or silently choose one tier
out of `asap/balanced/flex`.

**Why:** the OpenAI `/models` schema has no price fields; OpenRouter,
SailResearch, Together, DeepInfra and others each use a different shape. Hard
coding them does not scale and mispricing is worse than "unknown".

**Consequence:** `source='provider_api'` rows exist only for mapped providers;
manual always wins. Tiered payloads require choosing the tier in the mapping,
which becomes the billed price for that provider. Full spec:
[../specs/price-mapping.md](../specs/price-mapping.md).

### D42. Provider connectors: one declarative profile for prices, balance and health

**Decision (user, 2026-11-18):** the price mapping (D41) is the first of a
small family of per-provider **connectors** configured by the operator — same
engine, same click-to-pick UI:

- **catalog/prices** — `GET {base}/models` → prices (D41).
- **balance** — a provider-specific URL (e.g. SailResearch
  `/v2/usage/summary?range=30d`) + headers + pointers (`/balance`,
  `/available`, `/period_spend`, `/burn_rate`, `/days_remaining`), stored **per
  credential** in `balance_usd`/`balance_source='provider_api'`, refreshed on a
  schedule (default 15 min) with backoff.
- **health** — the endpoint used by the credential "Test" action.

Rules: URL + headers are editable per provider; headers may reference the
credential secret and are encrypted like other header values (D17); only
`http(s)`; block link-local/metadata IPs unless explicitly allowed; timeouts and
a small response cap; never log or store response bodies. A connector failure
never affects prices or routing. Balance is **advisory by default (warn)**;
hard gating is an opt-in per credential, because a provider balance can include
other products (SailResearch shares it with sailboxes) and can be stale.
`balance_unavailable`/`available: false` shows "unavailable", never `0`.

**Redirects and cookies (user, 2026-12-13):** a connector may opt in to
following redirects and keeping their cookies (`follow_redirects`, off by
default). With it on, at most five hops are followed by hand, every hop's
target goes through the same address guard as the original URL, and one cookie
jar per provider/kind/credential carries a gate cookie across the hops; a chain
that reaches the cap while using a cached jar drops that jar and retries once.
Credential headers are re-sent only to the original host and never across an
HTTPS-to-HTTP downgrade. A JavaScript browser check (`513`/`517`) is its own
failure, reports the page title, and is never retried: following the chain
again cannot pass it.

**Why:** providers behind a WAF (DiamWall on `spiderssense.com`, measured
2026-12-13) answer the first `GET` with `307` plus a five-minute cookie and the
payload only after that cookie returns. Refusing redirects makes such a
connector unusable, while reqwest's built-in redirect policy would follow the
target without running the address guard.

**Balance policy (user, 2026-11-18):** warn by default — show the balance and a
low-balance / “runs out in N days” warning, but keep routing unchanged. A hard
gate is **opt-in per credential** (`balance_gate: warn|block`), for operators
who trust the number; otherwise a stale or product-shared balance would refuse
requests for no good reason.

**Why:** every provider differs in path, parameters, auth headers and payload
shape; hard-coding them does not scale and silent fallbacks misprice.

### D43. Desktop builds via Tauri v2, with the gateway as a sidecar

**Decision (user, 2026-11-18):** ship Linux, Windows and macOS desktop builds as
a Tauri v2 app (stable `2.x`, not the 3 alpha). The app is a thin shell: it
picks a free loopback port, starts the **unchanged gateway binary as a
sidecar** with a per-app data directory, waits for `/health`, then opens a
window at `http://127.0.0.1:<port>`; it kills the sidecar on exit. No custom
webview assets and no duplicated UI build — the gateway keeps serving its
embedded console.

**Consequences:**

- Desktop data lives in the OS app-data dir; the gateway's zero-config start
  (D40) generates the master key there, so the first run shows the setup
  wizard. Tauri origins count as local, so no public-exposure banner.
- macOS and Windows artifacts must be built on their own runners (signing and
  notarization included); only Linux can be built on this host. CI provides the
  three-way matrix and uploads artifacts.
- Signing keys stay out of the repo: unsigned builds work, signed builds read
  secrets from CI.

### D44. Price units are part of the connector, with a live conversion preview

**Decision (user, 2026-11-18):** the operator declares how a provider's numbers
are expressed, instead of us assuming USD-per-million:

- `unit`: `per_million_tokens` | `per_token` | `custom`
- `multiplier`: applied to the extracted number (e.g. `0.01` for a provider that
  quotes cents)
- `currency`: ISO code; non-USD values are displayed as-is and only feed
  routing when an optional static `fx_to_usd` is supplied
- `display`: symbol/decimals for the table (e.g. `¢` with 4 decimals)

The mapping **preview** must show both the raw extracted value and the converted
USD-per-million value for the first entries, and **warn** when a converted input
price is implausibly low (<$0.001/M) or high (>$1000/M) — that is how a wrong
unit gets caught before saving.

**Why:** providers quote prices in different units (USD/token strings, USD per
million, cents), and guessing wrong misprices by 100x. Only the operator can
confirm the invoice.

### D45. The desktop service lives in the system tray

**Decision (user, 2026-11-18):** the desktop shell keeps the gateway running
in the background after the window is closed. Closing the window hides it and
leaves the tray icon active; the only user-facing way to stop the service is
"Quit Pareto AI" in the tray menu, which kills the sidecar before exiting.
The tray menu also offers "Open Pareto AI" to restore the window; a second
launch keeps focusing the running instance.

**Why:** the gateway is a long-running local service (routing, budgets,
telemetry); killing it because the user closed the window would break API
clients and scheduled work. An explicit quit keeps "stop the service"
deliberate.

### D46. The desktop gateway uses a fixed port, never a random one

**Decision (user, 2026-11-18):** the desktop shell must not open a random
port. The gateway listens on the fixed loopback address `127.0.0.1:8081` — the
same default as the headless server — so API clients and the operator always
know where the service is. Amends D43's startup sequence, which picked a free
port per launch.

**Consequences:** the desktop's gateway and the `pareto-gateway.service` daemon
share the port, so only one of them may run at a time (documented in
`docs/desktop.md`). If the port is taken by anything else, startup fails with
the log-tail error dialog instead of silently moving.

### D47. AUR package names: pareto-ai for the server, pareto-ai-desktop for the desktop

**Decision (user, 2026-11-18):** the server family is `pareto-ai` /
`pareto-ai-bin` and the desktop family is `pareto-ai-desktop` /
`pareto-ai-desktop-bin`; the release tarballs follow the package names. The
first naming (`pareto-gateway*` for the server, `pareto-ai*` for the desktop)
was dropped within the day; the old AUR packages are deleted rather than
migrated. Binary names (`pareto-gateway`, `pareto-desktop`) and the daemon
unit (`pareto-gateway.service`) are unchanged.

### D48. Drawers for sub-resource work, bottom sheets on phones

**Decision (user, 2026-11-18):** content that belongs to one selected record —
provider credentials, model discovery, connector editing — opens in a
right-edge drawer on desktop instead of expanding inline in a list. A drawer is
a modal task surface: the list stays visible as context, the task gets the full
height, and the panel slides in from the right. Below 40rem the same
`variant="drawer"` becomes a bottom sheet
(full width, about 92dvh, rounded top edge, safe-area padding). One variant
keeps pages from branching on the viewport.

Drawers are not the default for every dialog. Short standalone forms (new
provider, new key) and confirmations stay centred modals; confirmations sit
above a drawer when they belong to it. Content that is too wide for a drawer
(e.g. mix profiles and combo previews) keeps its wide centred modal. A
`size="lg"` drawer (56rem) exists for editors that show a sample or preview.

Creation and editing stay inside the drawer that owns the list (the
credentials drawer swaps between list and form) instead of stacking a second
dialog. Compact inline controls use `size="sm"` so selects and inputs match
`ui-button size="sm"` at 32px.

**Consequences:** `UiDialog` gains the sheet behavior and the `size` input, and
both appear on `/styleguide` (D28). The user drawer inherits the 34rem width
and the phone sheet. Inline expandable panels are no longer used for provider
credentials.

### D49. Upstream errors are captured for the operator, never for the caller

**Decision (user, 2026-11-19):** every failed attempt records an **error
detail** — the provider's `error.message`, its own `type`/`code`, its request
id, and the HTTP status — for all three failure paths: a non-2xx response, an
error event inside a stream, and a transport/timeout failure (which has no
provider text and records the transport message instead). The detail is stored
for **every attempt**, including attempts that failover later recovered.

Detail is bounded and redacted: message ≤512 characters (2 KiB is not used),
`type`/`code` ≤64, provider request id ≤128, and a non-JSON body falls back to
its first 512 characters. The credential secret, every custom header value, and
common key shapes (`sk-…`, `Bearer …`) are removed before storage; a value that
still looks like a secret is dropped entirely. No request or response body and
no headers are stored. Capture is always on, with no setting.

Storage: `telemetry_attempts` gains `upstream_status`, `provider_error_code`
and `error_detail`; `request_logs` gains `error_detail` for the final failure of
a request. `telemetry_attempts` keeps its existing 200-row-per-offering
retention, so per-attempt detail is a recent window; `request_logs` is the
durable record. `GET /api/logs` returns the final error class and detail and
gains `status`, `error_class`, `provider` and `offering` filters; a new
`GET /api/logs/{request_id}/attempts` returns every attempt with its detail.
The console shows this in `/logs` (row expansion) and in a 24-hour
provider-grouped error card on the dashboard.

The caller-facing message is unchanged: `/v1` keeps the fixed, secret-free
strings from `failure_from_class`. This entry is an explicit exception to D11:
a bounded error excerpt is metadata, not body capture.

**Why:** today the provider's response body is dropped at the source
(`server/src/upstream/mod.rs:356-363`) and only an error class survives, so an
operator cannot tell a bad model id from an exhausted account or a provider
outage. Exposing the same text to `/v1` callers would leak account and model
detail, which `error.rs` and the M3 contract deliberately avoid.

**Consequence:** a provider that echoes the API key in its error message cannot
leak it into the database; a very long provider error is truncated. Error text
in `telemetry_attempts` disappears after the 200-row window, which is accepted.

### D50. Breaker state, trips and manual reset are operator-visible

**Decision (user, 2026-11-19):** the in-memory breaker snapshot is exposed in
the console under `/providers`, grouped by credential with its offerings
nested, listing **every** pair that has state (closed and open) with its
consecutive-failure count, state, and the error class plus bounded, redacted
error detail of its last failure. Open pairs show `open_until`. A
`breaker_trips` table records each trip with provider, credential, offering,
time, consecutive-failure count, last error class and the same bounded detail;
rows older than 30 days are pruned on insert. The snapshot comes from memory and
resets on restart; the trip history survives it. An admin endpoint resets one
pair to closed, writes an audit entry, and is session-guarded with CSRF like
other admin mutations.

**Why:** after a trip, `decision_json` is the only trace
(`skipped_breaker_open`); an operator cannot see which pair is open, why, or
since when, and a restart erases the evidence. Trip rows are rare (one per five
consecutive failures), so persistence is cheap.

**Consequence:** a trip is recorded even when the process later restarts;
resetting a pair is an audited admin action, not a hidden operator trick.

### D51. Dashboard cards: one primary number, opt-in hover, small real charts

**Decision (user, 2026-11-19):** each dashboard card follows one skeleton —
icon, linked title, one primary number, supporting rows, and a pinned footer
status line — in a deterministic grid (4 columns at 1440px and above, 2 at
800–1439px, 1 below 800px) with equal heights. Cards opt into
`[interactive]="true"`; hover and focus-within strengthen the border with a new
`--border-hover` token and `--shadow-sm`, while only the title link navigates
(no whole-card click, so nested buttons stay honest).

Spend gets a seven-day priced-spend sparkline and Requests a stacked outcome
bar (priced, partial, unpriced, refused), both with text alternatives and no
per-point tooltip. A non-dismissible attention strip above the cards lists
credential problems and stale price/benchmark syncs when they exist. Empty
states inside cards use the new compact `ui-empty` variant; loading uses
skeletons. Recent activity keeps the dense table on desktop, capped at eight
rows, and a two-line list on phones.

**Consequences:** `UiCard`, `UiEmpty`, and the new `UiSparkline` gain variants
shown on `/styleguide` (D28). Unpriced spend is never drawn as zero. The
initial bundle warning budget rises to 850 kB for the richer dashboard; the
page stays a lazy chunk.

### D52. Balance units and provider presets

**Decision (user, 2026-11-19):** the connector unit rule (D44) applies to the
**balance** too, and providers are created from a **preset** instead of a
free-form "OpenAI-compatible" entry.

- `BalanceConfig.unit` mirrors the catalog unit without a token base:
  `multiplier` (default 1), `currency`, `fx_to_usd`, `display`, `note`. The
  multiplier applies to `balance`, `period_spend`, and `burn_rate`;
  `days_remaining` is a count and is never scaled.
- `BalanceConfig.subtract` (optional pointer) makes
  `balance = balance_pointer − subtract_pointer` **before** the multiplier.
  OpenRouter needs it: `/api/v1/credits` publishes total credits and lifetime
  usage, so remaining = `total_credits − total_usage`.
- Preview and refresh return `raw` (after subtract), `converted` (after the
  multiplier), and warnings for a non-positive multiplier, a negative or
  absurdly large converted balance, and a non-USD currency without FX.
- A non-USD balance without `fx_to_usd` is stored with its currency and is
  **ignored by routing and the balance gate**, exactly like a non-USD price.
- `providers.preset` is an additive nullable column (`openrouter`,
  `sailresearch`, `generic`); `kind` stays the wire protocol. The registry is
  code, and it reuses the connector templates so pointers and units have one
  source of truth.
- Creating with a preset seeds its catalog/balance/health connectors in the
  same transaction, enabled, with `updated_by = NULL`. An explicit
  base URL or connector document wins over the preset.
- `POST /api/providers/{id}/apply-preset` (admin, CSRF, audited) re-applies the
  defaults. A connector the operator saved (`updated_by` set) is kept unless
  `force: true`; the provider's base URL is never changed, so a mock/proxy
  override survives. The view reports one action per kind
  (`created`, `updated`, `overwritten`, `unchanged`, `skipped`).

SailResearch's balance template uses multiplier `0.01` with the note "quoted
in cents — verify against an invoice", matching its catalog prices.
OpenRouter's uses multiplier 1 and the subtract pointer.

**Why:** a balance quoted in cents was being read as dollars (100× too small),
while the same provider's prices were converted correctly; and configuring a
known provider by hand was error-prone. Presets are code so they stay in sync
with the templates and need no migration to tune a pointer.

**Consequences:** `providers` gains one indexed nullable column; connector
rows seeded by a preset carry `updated_by = NULL` as the "unmodified" marker,
so operator edits are never silently replaced. The UI calls the surface
**Provider setup** (tabs Prices / Balance / Health) and links to it with
`/providers?setup=<id>&tab=prices|balance|health`; API and DB names stay
`connectors/*`.

### D53. The console is styled with indented Sass, without a formatter

**Decision (user, 2026-11-19):** every stylesheet under `web/src` is indented
Sass (`.sass`), not plain CSS and not SCSS. `web/src/styles.sass` is the global
entry and `@use`s six partials in load order: `_fonts.sass`, `_tokens.sass`,
`_themes.sass`, `_base.sass`, `_utilities.sass`, `_components.sass`. Each
component points its `styleUrl`/`styleUrls` at its own `.sass` file, primitives
included. `sass` is a devDependency; Angular compiles the indented syntax once
it is installed.

**Why:** the user prefers the indentation-based syntax over CSS/SCSS braces,
and `@use` replaces the old `@import` entry list with an explicit, ordered
module graph. The converter output was checked against the previous production
CSS: the emitted global bundle is semantically identical (329 rules and
declarations, same order; only Sass's harmless `@charset "UTF-8"`, single- to
double-quote normalisation, and the removal of `calc()` inside `min()` differ).

**Consequences:** Prettier cannot parse indented Sass, so `just ui-fmt`
(`prettier --check src/`) skips these files and no auto-formatter exists; the
Angular build is the syntax check, and `src/app/style-extension.spec.ts` fails
if any `.css` file reappears under `web/src` (the allowlist is empty). Declaration
order is load order, so the `@use` list must stay fonts → tokens → themes →
base → utilities → components. Note: the requested decision number "D50" was
already taken by breaker visibility, so the styles decision is recorded as D53.

### D54. Automatic TLS for a public domain, off everywhere else

**Decision (user, 2026-11-19):** when the gateway is bound to a public interface
and `GATEWAY_PUBLIC_DOMAIN` is set, it obtains and renews a Let's Encrypt
certificate itself. The mode is chosen at startup by a pure decision:

| Bind | `GATEWAY_TLS` | Domain | Result | `tls.reason` |
| --- | --- | --- | --- | --- |
| loopback, RFC 1918, or link-local | any | any | plain HTTP | `local` |
| public | `off` | any | plain HTTP | `off` |
| public | `auto` | unset | plain HTTP | `no_domain` |
| public | `auto` | set | HTTPS on `GATEWAY_HTTPS_PORT`, HTTP→HTTPS on port 80 | `null` (`pending` until issued) |

Configuration: `GATEWAY_TLS=auto|off` (default `auto`), `GATEWAY_PUBLIC_DOMAIN`,
`GATEWAY_ACME_EMAIL`, `GATEWAY_HTTPS_PORT` (default 443), and
`GATEWAY_ACME_DIRECTORY` (default Let's Encrypt production; staging is
documented). The certificate store is `<data>/tls/` with `account.json`,
`fullchain.pem`, and `privkey.pem`; the two private files are mode `0600` and
writes are atomic renames.

Issuance uses **HTTP-01 on port 80** through a small listener that answers
`/.well-known/acme-challenge/*` and, once a certificate is active, `308`-redirects
every other request to HTTPS. It runs in a background task and never blocks
startup: the plain-HTTP listener on `GATEWAY_LISTEN` starts first and keeps
serving. A failure only sets `tls.error` and retries hourly. Renewal is scheduled
30 days before expiry; the new certificate is hot-swapped into the rustls
configuration that each new connection reads, so nothing restarts. HTTPS
responses add `Strict-Transport-Security: max-age=31536000`, and session cookies
are `Secure` by default (unchanged `GATEWAY_INSECURE_COOKIES=1` escape hatch).

The decision sits behind a `CertificateProvider` trait, so unit tests exercise
issuance success and failure with a fake and do not touch the network.

**Why:** a public gateway carrying API keys and admin sessions must not run on
plain HTTP, and asking the operator to terminate TLS in a separate proxy is a
setup step that gets skipped or misconfigured. Let's Encrypt over HTTP-01 needs
nothing but DNS and ports 80/443, which a gateway host already has.

**Consequences:** ports 80/443 are now used when TLS is active; binding 80 may
need privilege, and a firewall that blocks port 80 makes issuance fail (the
gateway still runs). No TLS is attempted on private/loopback binds, so the
desktop sidecar and `just dev` are unchanged (D43). A reverse proxy in front of
the gateway is still supported: it should talk to `GATEWAY_LISTEN`, and the
operator can set `GATEWAY_TLS=off` if the proxy owns certificates. Live issuance
cannot be verified in this repository's test environment (no public domain and
no ports 80/443); the decision matrix, challenge endpoint, redirect handler,
store, renewal math, status shape, and fake-provider outcomes are covered by
tests, and the README documents the live procedure and the staging directory.

### D55. Trunk-based development with short-lived branches and PRs

**Decision (user, 2026-11-19):** `main` is always releasable. Every change lands
through a short-lived branch (`feat/…`, `fix/…`, `chore/…`), a pull request, and
a green `CI` run before a squash merge. Documentation-only changes may go
straight to `main`. Releases are tags (`vX.Y.Z`) on `main`; hotfixes branch from
the tag. `main` is protected: no force-push, CI required.

**Why:** the repository is public, CI already runs on pull requests, and desktop
/ AUR / release workflows trigger from tags. Direct pushes to `main` bypass the
only check that exists.

**Consequence:** process rules live in [`CONTRIBUTING.md`](../../CONTRIBUTING.md)
for humans; [`AGENTS.md`](../../AGENTS.md) keeps the engineering rules and points
there, without assistant-specific phrasing. GitHub is the canonical remote (it
hosts CI and releases); Gitea remains a mirror.

### D56. A forgotten admin password is reset by a local operator command

**Decision (2026-11-20):** `gateway reset-password [--email <address>]
[--data-dir <path>]` resets one account's password directly against the SQLite
file. It reads the new password from a hidden terminal prompt (or one line on
`stdin` when it is not a terminal), never from an argument or environment
variable. In one transaction it deletes the account's sessions, revokes its
live API keys, flags forced rotation, and writes an `auth.password_reset_cli`
audit row with a `NULL` actor.

**Why:** with no public signup and no email delivery (D2), the last admin
forgetting the password is the remaining hard lockout. Filesystem access to the
data directory already implies control of `gateway.db` and `master.key`, so a
local command adds no trust boundary, while any remote recovery path would.
Reusing the admin-reset rules (D23) keeps revocation consistent. Alternatives
rejected: a loopback HTTP reset endpoint (any local process or web page could
reach it), extending `GATEWAY_ADMIN_PASSWORD` to update existing accounts
(persists in service configuration and would reset on restart), a
recovery-token file (same trust as the CLI with more moving parts), and deleting
the user row (loses audit attribution and account data).

**Consequence:** recovery requires filesystem access on the host and the binary
from the same release, because opening the database applies migrations. The
command resolves only `GATEWAY_DATA_DIR` (or `--data-dir`) and runs before the
rest of the configuration is parsed, so a malformed timezone, timeout, or master
key cannot block recovery. The desktop app's data directory must be passed
explicitly. The command does not reactivate a deactivated account; that still
needs an admin. Its audit row has a `NULL` actor, and `insecure = 0` because
`auth::audit` derives that column from the actor row with
`COALESCE((SELECT is_placeholder FROM users WHERE id = ?), 0)`, which a `NULL`
actor leaves at `0`; `detail.source = "cli"` identifies the row.

**Source:** [PR #11](https://github.com/mohamadkhani/pareto-ai/pull/11),
introduced by [`4a1782f`](https://github.com/mohamadkhani/pareto-ai/commit/4a1782f6ea0d3e77d54e84b5a03b15ecead118aa).

### D57. Setup closes at the first active administrator, and the last one cannot be removed

**Decision (2026-11-20):** while the process is not already `protected`, the
first-admin/setup path is refused when an **active real administrator** exists
(`is_placeholder = 0`, `role = 'admin'`, `is_active = 1`), not when any account
exists; a process already in `protected` still refuses every setup mutation.
The administrator guard is repeated inside the promoting and inserting
statements, so two concurrent wizard requests cannot both create an
administrator. The promotion forces `role = 'admin'` and `is_active = 1` and
revokes the local operator's live API keys, so the first password always yields
exactly one active administrator and no credential minted without a password
survives it. `PATCH /api/users/{id}` refuses a valid patch to the placeholder
with `409 local_operator` (invalid input is a `400` first), and refuses to
deactivate or demote the last active real administrator with
`409 last_active_admin`.

**Why:** skipping setup leaves the gateway as a trusted local operator, and the
console lets that operator create accounts before setting a password. With the
old "any account" gate, creating a normal user closed the first-admin path in
the same process; after the next restart the database was `protected` with no
administrator, and neither Settings nor the CLI could restore one. Checking the
same invariant from the other side exposed a second route to zero
administrators: an admin demoting or deactivating themselves.

**Consequence:** within one process, a non-admin account no longer closes
setup, so Settings can still promote the local-operator placeholder and set the
first password. After a restart `resolve_mode` sees any real account and reports
`protected`, so a database with only non-admin accounts cannot reach that path;
recover it with `gateway reset-password` and a direct role change (README).
Removing the last active administrator is a `409`; promote or activate another
administrator first. The placeholder is also filtered out of `GET /api/users`,
so the console never offers Edit or Deactivate for the one row the API refuses
to patch. A process already in `protected` mode still refuses setup mutations,
so this does not reopen a finished installation. The promotion repairs a
placeholder that an older build (or direct database access) demoted or
deactivated: role and status are forced. API keys minted while the gateway had no
password are revoked in the same transaction — after promotion they would act
with the administrator's `/v1` access (D23), so create new keys after setting the
password. Databases that already contain accounts but no administrator are not
repaired automatically: their mode is `protected`, and they need a manual role
change to recover.

**Source:** [PR #11](https://github.com/mohamadkhani/pareto-ai/pull/11),
introduced by [`4a1782f`](https://github.com/mohamadkhani/pareto-ai/commit/4a1782f6ea0d3e77d54e84b5a03b15ecead118aa)
and tightened by [`eb2ae47`](https://github.com/mohamadkhani/pareto-ai/commit/eb2ae473f4facf451dde5da7e68fb8542f7416ee).

### D58. Accounts cannot be created while the gateway is unprotected

**Decision (2026-11-21):** `POST /api/users` is refused with
`409 setup_incomplete` while the gateway is in `unprotected` mode. The rule
lives in `users::create_user`, so every caller inherits it. The only console or
HTTP way out of that mode is the first admin/password (`/api/setup/admin`,
exposed as Settings), which promotes the local operator;
`GATEWAY_ADMIN_EMAIL` plus `GATEWAY_ADMIN_PASSWORD` also promote the placeholder
during startup (`bootstrap::ensure_admin`, before `resolve_mode`).

**Why:** skipping setup lets the local operator use the console without a
password. Creating any real account in that state flips `resolve_mode` to
`protected` on the next restart (`real_user_count > 0`), and without an
administrator the instance has no way in: setup mutations are closed in
`protected`, the local operator has no password, and the CLI only resets
existing passwords. Blocking creation is the smallest rule that removes the
trap without weakening the mode: `protected` still cannot silently fall back to
`unprotected` when an administrator disappears, and no normal user is promoted
to administrator against their will.

**Consequence:** the order is fixed: skip setup (optional) → set the first
password → create accounts. While unprotected, the Users page disables
**New user** and points at Settings; the API answers `409 setup_incomplete` if
it is called anyway. The check uses the in-memory mode, not an administrator
count, so it cannot race with a concurrent first-admin creation: an account can
never commit while the process still considers itself unprotected. Databases
that already contain accounts but no administrator predate this rule and are not
repaired by it.

**Source:** [PR #11](https://github.com/mohamadkhani/pareto-ai/pull/11),
introduced by [`4a1782f`](https://github.com/mohamadkhani/pareto-ai/commit/4a1782f6ea0d3e77d54e84b5a03b15ecead118aa);
the service-level gate is [`4d0a14f`](https://github.com/mohamadkhani/pareto-ai/commit/4d0a14fcbbbe3fe1cb1f826200129f0e148f5d02).

### D59. API keys inherit their owner's access; key grants only narrow

**Decision (user, 2026-11-21):** an API key with no grant rows of its own
inherits its owner's verdict. A key with at least one grant is an explicit scope
and still intersects with the owner's verdict: it may narrow the owner's access
but never widen it. A `deny` row on either subject still wins, and a key whose
owner is denied stays denied.

**Why:** keys are credentials of the account, not independent principals. Users
create their own keys (`POST /api/users/{id}/keys` is self-or-admin) and the
console's create-key flow has no grant step, so requiring a separate grant set
for every key produced keys that were denied on arrival until an admin
duplicated the account's grants by hand.

**Consequence:** granting an account covers every key it creates. This includes
keys that already existed with no grants: a zero-grant key that was inert
before this change becomes live with its owner's access. Before deploying, list
them:

```sql
SELECT k.id, k.prefix, k.user_id, k.last_used_at
FROM api_keys k
WHERE k.revoked_at IS NULL
  AND NOT EXISTS (SELECT 1 FROM grants g
                  WHERE g.subject_type = 'api_key' AND g.subject_id = k.id);
```

To scope one key (for example, a CI key limited to a single model), add grant
rows for that key; it then becomes an explicit scope. For a `user` account the
first key grant replaces inheritance for every resource, so a key that must keep
the account's other models needs `allow` rows for them too. An admin's key is
already allowed by default, so only `deny` rows restrict it and `allow` rows
change nothing. A `user`-owned key with only `deny` rows therefore denies
everything, matching the previous explicit-set behaviour; an admin-owned key
with a `deny` row allows everything except that resource. Key-level scoping is
not a security boundary while users may create their own keys: a user can
always mint a key without grants. It limits blast radius for admin-issued keys.
This supersedes the "effective access = user verdict AND key verdict" sentence
of the D9 note.

**Source:** [PR #12](https://github.com/mohamadkhani/pareto-ai/pull/12), commits
[`5bdc2d4`](https://github.com/mohamadkhani/pareto-ai/commit/5bdc2d4640ff99b2683b85958de79f72133bfe0b)
and [`bd7323f`](https://github.com/mohamadkhani/pareto-ai/commit/bd7323f8f5243b99f0eda4976222ea2e69eb379f);
the M4 spec is [`m4-access-money.md`](../specs/m4-access-money.md).
### D60. Two provider spellings of one model share a catalog row

**Decision (2026-11-21; registry layer 2026-11-22):** discovery and the
OpenRouter price sync resolve an upstream id to an existing `models` row in
this order:

1. the exact `canonical_name`, ignoring ASCII case (`COLLATE NOCASE`, unchanged);
2. one or more **external canonical keys** from the `model_registry` table,
   united across sources in a fixed order (`models_dev`, then `openrouter`):
   * `models_dev` — `canonical_model_id` from
     `https://models.dev/api.json`, the primary source because it maps most
     entries across providers the gateway does not route to;
   * `openrouter` — `hugging_face_id` from
     `https://openrouter.ai/api/v1/models`, refreshed by the price sync.
   A source that reports several canonical ids for one alias is ambiguous and
   is skipped. If the union of keys names exactly one catalog row, that row is
   used; if it names several, the catalog identity below may choose among those
   candidates only, and if it cannot the write is ambiguous (an existing
   offering is kept, while a genuinely new id still gets its own row);
3. a unique **catalog identity**: the tail id (part after the path vendor),
   lower-cased with every run of non-alphanumerics collapsed to `-`, with
   `:free`/`:batch` kept as a distinct tag. Tier markers and date/build stamps
   are **not** stripped for this identity;
4. otherwise a new `models` row is created.

The spelling identity only counts when the normalized tail is specific enough
to name a model: it carries an ASCII digit (`gpt-4o`, `glm-5-3`) or at least two
tokens (`claude-opus`). This is a structural rule, not a word list: that path
has no vendor-alias table and no generic-name allow/deny list. A bare word
(`flash`, `auto`, `chat`) never joins rows; two providers using the same bare
word may mean different models.

The registry is populated by `gateway sync-model-registry [--source
models_dev|openrouter|all]`, an operator command that needs only the data
directory. The OpenRouter layer is also written by the existing **Sync prices**
action, because that payload already carries `hugging_face_id`. The server never
fetches either registry at startup. A refresh replaces one source atomically; a
malformed payload is rejected before any delete, so the previous rows survive,
and a payload that would keep less than half of a source's distinct aliases is
refused with the old rows intact. Each source's canonical keys are united, with
models.dev first; a source that reports several canonical ids for one alias is
ambiguous and is skipped, and several catalog rows under the union is ambiguous
for a write — never a guess.

The live need: SailResearch publishes `deepseek-ai/DeepSeek-V4.1-Flash-1017`
while OpenRouter publishes `deepseek/deepseek-v4.1-flash-1017`. With only
case-insensitive name equality the catalog held 394 models for 397 offerings,
and 7 of Sail's 10 models appeared as their own rows although OpenRouter had
the same weights. The spelling identity joined 8 of the 10 pairs; models.dev
maps 9 of the 10 Sail ids to a canonical id (including
`google/gemma-4-12B-it`, which OpenRouter does not host), and OpenRouter's
`hugging_face_id` covers the 8 it hosts. The remaining
`nvidia/Gemma-4-31B-IT-NVFP4` has no external reference and stays separate.

A one-time repair in `db::open` merges rows that differ only by ASCII case
(`Auto` / `auto`), then rows that already share a spelling identity, keeping the
oldest row (its spelling and non-NULL metadata win, empty fields — including
`[]` modalities — are filled from the duplicates), repointing offerings,
benchmarks, overrides, token caps, grants, and usage events. Conflicting benchmark rows and
overrides keep the keeper's value, token-cap usage is summed, and a colliding
grant keeps the keeper's mode. It is guarded by
`db_meta.model_identity_repair_v1`, so it runs once per database. The repair
runs before the registry is populated, so it only uses the spelling identity;
later discoveries use the registry through the write-time index.

**Why:** a model is a property of the weights, not of the provider's naming
scheme. An external canonical id is the strongest available signal when it
exists; the spelling identity is the offline fallback for providers, models, or
builds the registry does not cover. The rule set needs no per-model mapping in
this repository, and the registry is data with provenance rather than code.
The benchmark matcher (D38) keeps its own, fuzzier rules — tier/date stripping,
vendor aliases, and generic-token guards — because a published score is
model-level; that code predates this decision and is not used to pick a catalog
row.

**Consequences, accepted deliberately:** the stored spelling belongs to
whichever provider created the row first and is never rewritten; `/v1/models`
lists that spelling once, while routing still accepts each provider's own
`upstream_model_id`; the benchmark matcher stays fuzzier than catalog identity
because a published score is model-level (D38), so `deepseek-v4-flash` and
`deepseek-v4-flash-0731` share a score but not a catalog row. The registry is
optional: without it the spelling identity still works, and an unreachable
source never fails discovery or a price sync. The models.dev license is still
unverified in this repository (see
[`03-data-sources.md`](03-data-sources.md)); confirm the upstream terms before
redistributing derived data. An operator who deliberately creates two rows
under one canonical id gets no automatic merge, and a later discovery for that
id is ambiguous rather than a guess.

**Amended by D73:** the `/v1/models` sentence above is historical. The listing
now advertises each offering's `upstream_model_id`, merged to one entry per
callable id; the internal `models.id` and `canonical_name` are accepted aliases.

### D61. The model-level enable flag is the cross-provider routing switch

**Decision (2026-11-25):** `models.enabled` is the kill switch for a catalog
model. When it is 0, every offering of the model is excluded from routing,
combos, the catalog-pool preview, and `/v1/models`, including offerings created
after the switch was flipped. `offerings.enabled` stays the per-provider choice;
the model flag overrides it without rewriting it, so enabling the model again
restores each provider's own setting. The admin console writes the offering
flag when a provider is selected and the model flag when **All providers** is
selected.

**Why:** `offerings.enabled` alone cannot express "no provider may route this
model". A provider discovered later creates a new offering that defaults to
enabled, so a disable applied only to today's offerings would silently come
back on tomorrow. The catalog already identifies one model across provider
spellings (D60), so the model row is the correct entity for a switch that must
cover future offerings. Keeping the two flags independent also preserves
operator intent: a model disabled globally does not erase which providers were
individually disabled.

**Consequences, accepted deliberately:** a disabled model is invisible to
`/v1/models` and to routing even while its providers and offerings stay enabled
in the admin catalog; the Models page hides disabled rows by default (the
**Show disabled** switch, labelled with the hidden count, reveals them), shows
`disabled (all)` on the revealed row, and blocks a per-provider enable until the
model is enabled again. The page's row selection and its batch **Enable
selected** / **Disable selected** actions follow the same scope rule as the
single-row switch: with a provider selected they flip that provider's offerings,
with **All providers** selected they flip the model flag, and a model disabled
for every provider is skipped (and called out) when a provider-scoped batch
tries to enable it. Discovery and the price
sync still record new offerings and prices for a disabled model — the catalog
stays complete — but they are not routable. A genuinely new model identity gets
its own row and is enabled by default; only a spelling or registry match to the
disabled row inherits the switch.

**Source:** commit
[`b7fe1db`](https://github.com/mohamadkhani/pareto-ai/commit/b7fe1db6b8a2d88fd2ab8c6d6cd8f5d12530025f).

### D62. No message-count limit on `/v1/chat/completions`; the body size is the bound

**Decision (2026-11-25):** the data plane accepts any number of `messages` in a
request. The only local bound on conversation length is
`GATEWAY_MAX_BODY_BYTES`, whose default rises from 4 MiB to 32 MiB. The
`MAX_MESSAGES = 200` constant is removed.

**Why:** the 200-message cap came from the initial scaffold (`7000c88`,
2026-11-16) without a decision record, and it made the gateway stricter than the
upstream about the shape of a valid request. A provider such as SailResearch
serves a conversation of several hundred short messages directly; through this
gateway the same conversation was refused with
`invalid_request: \`messages\` must contain at most 200 messages`. The cap also
protected nothing real: cost and memory follow bytes and tokens, not the number
of array items, and a 300-message conversation of short turns is a few hundred
KiB — far below the byte limit. The genuine ceiling already exists in the
offering's context window, enforced before dispatch by
`400 context_length_exceeded`.

**Consequences, accepted deliberately:** memory per in-flight request is now
bounded only by `max_body_bytes`, so an operator who raises it past 32 MiB is
trading RAM for longer conversations; a request that exceeds it still fails with
`invalid_request` and its `bytes_in` is recorded. Clients that used the 200
cap as an early, cheap error now either fit under the byte limit or reach
upstream and receive `context_length_exceeded` instead. Two related limits are
unchanged: `max_tokens` is still clamped to the offering's output limit, and
non-streaming responses still buffer at most 32 MiB. The test that proved
"exactly 200 passes, 201 fails" is replaced by one proving a 1000-message
conversation is accepted.

### D63. A combo advertises the smallest eligible member's context window

**Decision (2026-11-25):** the `context_length` of an advertised `combo:<name>`
entry in `GET /v1/models` is the minimum effective context over the combo's
**eligible** members — an enabled offering of an enabled provider and an enabled
model (D61), with the offering's `context_override` winning over the model value,
exactly as for a plain model entry. Members with an unknown context are ignored;
when no eligible member has a known context the field stays null.
`max_output_tokens` and price stay null. A `pool = "all"` combo has no explicit
members, so its context stays null. The advertised value is informational only:
routing still filters context per candidate (`context_fits`), so a request larger
than the minimum is served by the members whose window fits it, not refused.

**Why:** a combo is addressable like a model, so a client sizes its prompt from
the advertised window. A null gives the client nothing, and any single member
overstates what the smallest one can accept. The minimum is the window a client
can rely on no matter which member the router picks.

**Consequences, accepted deliberately:** the value tracks a member's context and
enabled state and is not a hard gate; a caller that ignores it and sends a larger
prompt still succeeds while a large-context member is eligible. `pool = "all"`
combos stay null because their candidate set is the whole catalog and a minimum
there would advertise the smallest catalog model's window.

### D64. The request log names its real target, and its origin error is durable

**Decision (2026-11-26):** `request_logs` records the identity of the target that
actually served a request, and `GET /api/logs` returns it with the resolved names,
so the console never resolves catalog GUIDs itself:

- Migration `0021_request_log_target.sql` adds three nullable columns:
  `credential_id`, `upstream_status`, `provider_error_code`, written by settle
  from the settled offering's final attempt (the last `decision.samples` entry
  for that offering). `credential_id` references `provider_credentials` with
  `ON DELETE SET NULL`. No backfill: rows written earlier read as unknown.
- `list_request_logs` joins `offerings → models, providers` and
  `provider_credentials`, so each entry carries `provider_id`, `provider_name`,
  `model_id`, `model_canonical_name`, `model_upstream_model_id`, `credential_id`
  and `credential_name`. `list_attempts` returns the same shape per attempt. The
  raw offering/credential ids stay on the wire for filters, links, and debugging.
- The console (`/logs`) drops the offering GUID column and replaces it with one
  **Provider / credential** column: the provider's name (which doubles as the
  control that narrows the log to that provider) with the serving credential's
  label on a second line. The provider control is a new link-style primitive,
  `<ui-link-button>` (documented on `/styleguide`, D28): it inherits the
  surrounding font and line instead of carrying a `ui-button`'s control height
  and padding, so both lines share one left edge and one text size. A request
  that has a provider but no credential — one settled before the migration —
  shows the provider alone, and a row with neither shows a dash. Two facts with
  different owners therefore share one cell without a second 36-character
  column. The token counts stack the same way: input tokens on the first line,
  output under it. The model cell shows the requested
  name plus the resolved `canonical_name · upstream_model_id` when they differ,
  and links to `/models?model=<id>`, an **exclusive** filter on the Models page
  that ignores and clears the search and the price/quality caps and opens the
  model's detail dialog. The per-attempt table keeps Provider, Model and
  Credential as separate columns: there each attempt's target genuinely is a
  different fact.
- Per-request cost uses adaptive precision (two decimals at `≥ $1`, four at
  `≥ $0.01`, six decimal places below with trailing zeros trimmed: `0.000123456`
  prints `$0.000123`, and a value that rounds to zero at six decimals prints
  `$0`) so a sub-cent request no longer renders as `$0.00`; a pre-send refusal
  shows `—`, never a silent zero.
- The Cost, Tokens and Latency columns print their number with a thin decorative
  (`aria-hidden`) bar filled in proportion to the largest value in the same
  column among the loaded rows, and there is no text colouring.
- Expanded details show **all** raw identifiers in a collapsed block, and an
  **Origin error** block (class, provider status, provider code, bounded redacted
  provider message) whenever the row carries a provider-side origin — the
  provider's own HTTP status, its error code, or its bounded redacted message.
  The block stays closed for the gateway's own pre-send refusals and rejections
  (budget, token cap, access, invalid body, unknown model, context overflow, key
  TPM), whose origin is the gateway, not a provider.

**Why:** the request log is the operator's only window into a bad request, and a
row that showed a 36-character offering GUID and two-decimal cost told them
neither what was actually called nor what it cost. The credential and the
provider's own status/code existed only in `telemetry_attempts`, which keeps the
newest 200 rows per offering and prunes the rest (D49), so the log lost the
identity of anything older than that window.

**Consequences:** an additive schema change and an additive wire change; every
existing field stays, so `/api/logs` clients other than the console are
unaffected. The durable `credential_id` is the *final* credential — a request
that failed over tried several, and those remain visible per attempt. No request
or response body is stored: the "origin error" is the bounded, redacted provider
message D49 already captures, surfaced at request level with its status and code
(D11 stays in force for bodies).

### D65. The Models page's active view keys on routability, not the model flag alone

**Decision (2026-11-27):** the default ("active only") view of the Models page
shows a model only when routing would actually consider at least one of its
offerings — the offering, its provider, and the model are all enabled. In
All-providers scope this is `routable_offerings > 0`; in provider scope it is
the offering's own `enabled`, the row's `provider_enabled`, and
`model_enabled` together. The overview gains `AllModelsRow.routable_offerings`
and `ProviderModelRow.provider_enabled`, both fed by the one joined query (the
provider's `enabled` flag is selected in SQL; the routable count is counted in
`aggregate`) so the console keeps its single fetch.

**Why:** D61 made `models.enabled` the kill switch but left the page deciding
"active" from `model_enabled && offerings_count > 0`. That reported a model as
active whenever it still had offerings, even after an operator disabled every
one of them, or when its only providers were themselves disabled; routing
skips both cases, so the active list showed models no request could reach. The
same gap let an enabled offering on a disabled provider appear as active in
provider scope, because the row never saw the provider's flag.

**Consequences, accepted deliberately:** a model with `model_enabled` true but
no routable offering now hides under **Show disabled**, labelled with the hidden
count, rather than in the active list; the operator turns one offering (or its
provider) back on to bring it back. The status badge in provider scope reads
`provider disabled` and its tooltip names the provider switch, and the detail
dialog explains the same. `model_enabled` keeps its D61 meaning — it is still
the authority that overrides per-offering flags — and `routable_offerings`
never rewrites any flag; it is a read-only count for the view. Two wire fields
are added (`routable_offerings`, `provider_enabled`), an additive change.

### D66. A combo can filter its members by capability, with every filter off by default

**Decision (2026-11-29):** a combo carries four optional filters that narrow
which members it may route to:

- `require_reasoning` — only members whose capability claim says they reason;
- `required_efforts` — only members that accept every listed effort label
  (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`);
- `min_context_length` — only members whose effective context window is at
  least this large;
- `default_effort` — the `reasoning_effort` added to a request that names none.

`default_effort` is the only one that changes the request body; it never
overwrites an effort the caller sent, and it skips a body that already carries
a `reasoning` object. Every column is `NULL` by default, so a filter nobody
set excludes nobody, and the four apply to both `pool = members` and
`pool = all` combos. The filters run inside `combos::resolve_pool`, so the
runtime choice, `POST /api/combos/preview`, and `GET /v1/models` all see the
same members. A model that states no effort labels never satisfies
`required_efforts`: unknown is not taken for yes.

### D67. Capability facts belong to the offering, not the model

**Decision (2026-11-30):** a capability claim is stored per offering in
`offering_capabilities`, one row per `(offering_id, source)`, and never read
from `models.capabilities_json`. A model reached through two providers is two
different things to call: one provider may publish
`"supported_parameters": []` for a model while its own deployment
demonstrably accepts `reasoning_effort` (verified by calling it: 4 completion
tokens with no effort, 74 with `high`). The model-level column was written by
the OpenRouter sync and describes only OpenRouter offerings, so reading it for
another provider's offering told the client about the wrong provider.

Three sources, strongest last: `declared` (the provider's own `GET /models`,
rewritten on every discovery run), `manual` (an operator's `PUT
/api/offerings/{id}/capabilities`, which discovery never touches), and
`observed` (a settled request that carried an effort and came back with
reasoning tokens — additive only, never a removal). Reading merges them with
`observed > manual > declared` for `supported` and `default_effort`, and
takes the union of `efforts`, because each label is separate evidence that
the label was accepted. When no source states anything the answer is `null`:
unknown, never "cannot reason".

`models.capabilities_json` stays, but only for the display name the model
list shows; it is no longer a source for any reasoning decision. Migration
`0023` backfills the OpenRouter offerings' `declared` row from it so an
existing setup keeps advertising what it advertised before, and leaves every
other provider's offerings with no claim — the honest state, since their
provider never said anything.

### D68. Monotonic ULIDs, lazy decision loading, and live SSE with in-flight request logs

**Decision (2026-12-02):** every new server-generated identifier (`request_id`,
users, providers, models, offerings, credentials, combos, mix profiles, grants,
API keys, sessions, and sync runs) is a 26-character monotonic Crockford-Base32
ULID (`server/src/ulid.rs`, stamped in `server/src/request_id.rs` via
`MakeRequestUlid`). Request logs (`GET /api/logs`) paginate and stream around
that ULID key:

- `list_request_logs` builds dynamic predicates with `QueryBuilder` and orders
  by `request_id DESC` on the primary key index (with secondary composite
  indexes added in `0025_request_logs_indexes.sql`), accepts `before_request_id`
  for older pages, `after_request_id` for catch-up after an SSE gap, and
  `request_id` for range-indexed prefix or exact filtering on `request_id` (and
  escaped prefix matching on `client_request_id`).
- `decision_json` is omitted from `GET /api/logs` and `GET /api/logs/stream`
  responses and fetched on demand through `GET /api/logs/{request_id}/decision`
  when an operator expands a row's details. When an in-flight row settles while
  its details panel is open, the console re-fetches both `decision` and
  `attempts` because the routing decision evolves during execution (failovers,
  credential rotation, final outcomes, and sticky pin updates).
- `LiveLogHub` (`AppState.live_logs`) tracks in-flight requests in memory from
  the moment `chat::execute` dispatches an upstream attempt (`lifecycle =
  "in_flight"`) until `settle` finishes (`lifecycle = "settled"`), guarded by an
  RAII `InFlightGuard` so early errors or task aborts never leak an in-flight
  row. `list_request_logs_with_live` prepends matching in-flight entries to the
  first page, and `GET /api/logs/stream` pushes `started` and `settled`
  Server-Sent Events in real time.

**Why:** loading 50 multi-kilobyte `decision_json` blobs on every `/api/logs`
poll made the request log slow and heavy, while random UUID v4 primary keys
fragmented the SQLite B-tree and required a composite `(occurred_at,
request_id)` cursor. Monotonic ULIDs sort chronologically as plain text, support
short prefix filtering, and let SSE reconnects catch up with a single
`after_request_id` bound while in-flight requests remain visible in memory.

**Consequences:** request logs paginate exclusively by `before_request_id` /
`after_request_id` on the ULID primary key. In-flight state lives in memory only
and is replaced in place when the `settled` event arrives.
`0025_request_logs_indexes.sql` is frozen byte for byte: sqlx checksums the whole
file, comments included, and any later edit stops startup on a database that
already applied it with `migration 25 was previously applied but has been
modified`. Its header still names `0022` because those are the bytes that were
applied; only a recreated database would allow correcting that comment.

### D69. A catalog pool can be filtered by price class

**Decision (user, 2026-12-02):** a `pool = 'all'` combo stores one
`price_class` field — `any` (default), `free`, or `paid` — and keeps only the
offerings of that class. It is the only way to build a free-only or a paid-only
combo: `max_mix_price_per_m` cannot express it, because a zero cap is rejected
and the mix price deliberately excludes `request_fee`.

Rules:

- **Free** means the offering's price row is a known zero: `input_per_m` and
  `output_per_m` are both `0`, `cache_read_per_m` and `cache_write_per_m` are
  `0` or absent (they fall back to input), `reasoning_per_m` is `0` or absent
  (it falls back to output), and `request_fee` is `0` or absent. The same
  fallbacks are what `mix_price` uses, so a row is free exactly when every
  component the blend would charge is zero.
- **Paid** means a known price with at least one non-zero component above.
- A row with no price, a missing input or output component, or
  `variable_price = 1` is neither free nor paid: it appears under `any` only
  and is excluded from the two filtered classes as `unpriced`. The `:free`
  suffix in a model id is not a signal and is never consulted.
- The class is a constraint in its own right: `pool = 'all'` still requires at
  least one of `min_quality`, `max_mix_price_per_m`, or a non-`any`
  `price_class`. A free-only pool therefore needs no dummy quality floor or
  price cap.
- `price_class` applies to catalog pools only. `pool = 'members'` rejects any
  value other than `any`, because an explicit member list already names
  offerings by id.

**Why one three-state field:** "free only" and "paid only" are mutually
exclusive answers to one question, so a single `price_class` cannot contradict
itself the way two booleans could, and a switch cannot represent "paid only"
at all.

**Consequences:** migration `0026` adds the column with default `any`, so every
existing combo keeps its behaviour. The combo API reads and writes
`price_class` as a string; the preview and `decision_json` gain the exclusion
reasons `not_free` and `not_paid` and reuse `unpriced` for an unknown price.
Rows without a price now behave differently in one place: a free-only pool
excludes them even when no price cap is set. The admin console exposes the
choice as a segmented control in the Pool section, built on the new
`ui-segmented` primitive.
### D70. Connector fields are numeric expressions, not JSON Pointers

**Decision (user, 2026-11-28):** every connector field that used to hold a JSON
Pointer now holds a **numeric expression**. A lone path is the common case; the
language also allows arithmetic, so one field can be scaled, offset by a
constant, or read from two paths at once:

```
$.pricing.prompt                        a path
$.pricing.prompt * 1000000              a scale factor
$.totals.credits - $.totals.usage       a difference of two paths
max($.balance, 0)                       a function
```

- **Grammar.** `$` is the document root (one catalog entry, or the whole balance
  response). A path is `$.key`, `$.key.key2`, `$.data[0].id`; keys use letters,
  digits, `_`, and `-`, and an array index uses `[n]`. Operators are `+ - * /`,
  unary minus, and parentheses; functions are `min`, `max`, `abs`, `round`,
  `floor`, `ceil`. There is **no** comparison, logic, or assignment: the
  language answers "what number is here", nothing more.
- **A hyphen is a key character, so subtraction needs a space.** `-` is legal
  inside a key, and provider keys commonly use it. `$.a-1` therefore reads the
  key `a-1`; write `$.a - 1` to subtract. A price field may also be a bare
  number literal (`0`, `0.5`, `-1`) when a provider publishes a constant
  price; a lone-path field may not.
- **Lone-path fields.** `entries`, `model_id`, `modalities_input`,
  `modalities_output`, `context_length`, `max_output`, `available`, and
  `ok_pointer` accept a single path only; arithmetic in one of them is refused
  with the field name and column. They are read for their raw JSON value
  (string, array, boolean), never as a number.
- **Numbers from text.** A JSON number is a number. A string is a number after
  `trim`, a dropped leading or trailing currency symbol, valid `,`/`_`/`'`
  thousands grouping, and accounting parentheses read as negative (`(5)` is
  `-5`). `null`, a boolean, an array, an object, and text that is not an amount
  are **errors**, never zero (D10/D37).
- **No `default`.** A field either produces a number or fails; a free model's
  price comes from the provider's own `0`, or from a literal `0` in the
  expression. There is no second way to spell a constant.
- **`unit` is unchanged.** The expression only says which number to read;
  `unit.source`, `unit.multiplier`, and `fx_to_usd` apply afterwards (D44), so
  a per-token price is read as a path and the engine multiplies by `1e6`.
- **Negative results follow D37.** A negative component is `NULL` with
  `variable_price = 1`, the UI shows `variable`, and routing imputes the neutral
  0.5 price score. A negative *balance* is refused outright: a remaining amount
  cannot be negative.
- **Failures are per field.** A division by zero, a missing path, or a
  non-numeric value fails that field: a required price or the balance skips that
  entry and is counted; an optional price or spend field is `NULL` with a
  warning. The rest of the document still applies.
- **`balance.subtract` is removed.** A subtraction inside the `balance`
  expression says the same thing without a second field that could silently
  disagree with the first.
- **Retired syntax.** The `/path` JSON-Pointer form is refused with a message
  naming the field and column. `connectors::migrate_pointer_fields` rewrites
  every stored document mechanically at the migration boundary (`/a/b` ->
  `$.a.b`, `/a/0/b` -> `$.a[0].b`, folding a stored `subtract` into `balance`),
  guarded by `db_meta.connector_expression_fields_v1`; a document that does not
  validate after the rewrite is left untouched and retried on the next start
  rather than aborting startup.
- **Bounds.** An expression is at most 512 characters and nests at most 32
  parentheses (unary minus counts), enforced by the parser.

**Why:** providers that publish prices under a shape a mapping can reach still
express them in ways a bare path cannot: dollars-per-token strings, a separate
total and usage, an amount quoted with a currency suffix, or a field that is
simply absent and must stay absent rather than become a fake zero. A bare path
forced the engine to grow one special case per shape (`subtract`, `multiplier`,
a non-numeric branch); an expression makes the shape the operator's explicit
statement and keeps the engine uniform. Rejecting `default` and the `/path` form
keeps one behaviour per input: absent is absent, unreadable is an error, and
there is one syntax to read, test, and document.

**Consequences, accepted deliberately:** the mapping is more powerful than a
pointer, so the preview must show the raw value and the converted value for each
sample (it already does) for the operator to confirm a `* 1000000`; the parser
lives in `server/src/expression.rs`, and the dialog re-implements only a shallow
check (illegal character, unbalanced parenthesis, malformed path, operator in a
lone-path field) while the server stays authoritative on save and in preview;
`context_length` stays a lone path, so a provider that publishes `"1M"` (a
string) leaves that field empty rather than converting it; and every test
fixture, template, and preset moved to `$.` in the same change, so the retired
syntax has no remaining caller.
### D71. OpenRouter per-provider offerings, pinned provider, and combo ordering knobs

**Decision (2026-11-27):** OpenRouter fronts many upstream providers and quotes
a *different price per provider* for the same model through
`GET /api/v1/models/{author}/{slug}/endpoints`. The gateway stops treating an
OpenRouter model as one aggregated offering:

1. **Storage.** Each upstream provider becomes its own offering under the
   single managed `openrouter` provider row (one credential, many offerings).
   Two columns carry it: `offerings.route` (the provider slug from the
   endpoint's `tag`, e.g. `azure`; `''` for every non-routed offering) and
   `offerings.routing_json` (the request-body fragment that pins it, e.g.
   `{"provider":{"order":["azure"],"allow_fallbacks":false}}`). The unique key
   becomes `(provider_id, upstream_model_id, route)`; the aggregated
   route-less offering is still written so a model whose endpoint lookup
   fails keeps serving.
2. **Sync.** `run_sync` fetches the catalog, then every managed model's
   endpoints (bounded concurrency, per-model failures logged and tolerated)
   *before* the transaction, and writes one priced offering per route. A
   successfully parsed lookup is the complete provider set: a route it no
   longer lists is marked `route_removed_at` (a sync-owned timestamp) and
   recorded as `pruned_routes` in the run's `detail_json`. The marker excludes
   the route from routing — the row is never deleted and its `enabled` is
   never changed, so telemetry, usage attribution, breaker history, headers,
   overrides, and an operator's own `enabled = 0` disable all survive. A later
   sync that lists the route again clears `route_removed_at`, restoring the
   route and refreshing its routing fragment. A lookup that *errors* leaves the
   model's rows untouched, and a successful lookup with an empty endpoint list
   marks every route removed. The routed models and any changed route prices
   are recorded in the run's `detail_json`. Because a full sync makes one
   lookup per managed model (~477 on 2026-12), the fan-out has an overall
   120 s deadline in addition to the 30 s per-request timeout: a model the
   deadline does not reach keeps its aggregated offering, so a slow upstream
   cannot make one sync run unbounded. `POST /api/sync/openrouter`
   starts the run in a spawned task and answers `202` with the run id instead
   of holding one admin request open for up to two minutes;
   `GET /api/sync/openrouter/status` reports `running` and `running_since`
   while it is in flight, the console polls it, and a second trigger answers
   `409` rather than queueing a duplicate. The spawned task owns a pool clone,
   so a client disconnect cannot cancel it after the catalog write but before
   the run and audit rows are recorded.
   Removed routes stay in `GET /api/offerings` for the admin to inspect,
   disable, or delete. The member picker and the routing queries filter them
   out, so the runtime still never selects one; editing a combo drops such a
   member from its saved list, because a row that cannot take traffic should
   not stay in the member chain.
3. **Routing.** The request path merges `routing_json` into the upstream body
   (the fragment wins over a client-supplied `provider`; `model`, `messages`,
   `stream`, and `max_tokens` are written last and never overridden), so the
   provider whose price we ranked is the provider that runs. An offering whose
   `route_removed_at` is set is excluded from routing. When a model has a
   *routable* routed offering (offering, provider, and model all enabled and
   the route not removed), its route-less aggregate is dropped from
   plain-model and catalog-pool candidates (`drop_superseded_aggregates`);
   explicit combo members are left alone because the operator named those
   rows.
4. **Combo knobs.** A `pool = all` combo carries two ordering axes: the
   **model chain** and the **provider axis**. The model chain is `sort` →
   `sort_2` → `sort_3`, each one of `price` (cheapest model first), `quality`
   (best model first), `speed`, or `reliability`; a tie on one axis falls
   through to the next, and the three axes must be distinct (validation
   rejects a repeated axis, and the form re-picks the lower slots so it can
   never submit one). Defaults are `price`, `quality`, `reliability`, which
   keep the previous first-axis behaviour and add deterministic tie-breaking
   — before this, a price tie fell back to the weighted score's internal
   tie-break (latency, then id), which was neither documented nor intended.
   The provider axis `provider_selection` (`mix_price` — cheapest at the
   combo's own blend — `speed`, or `reliability`) orders the providers of one
   model once it is chosen, and is deliberately separate from the model chain:
   quality is constant across a model's providers, so a quality-first combo
   still wants the cheapest provider of the chosen model. A member pool keeps
   its explicit strategy order.
5. **Stickiness tolerance.** `stickiness.price_tolerance_pct` (0-100, default
   5) keeps a session on its pinned provider while it costs no more than that
   much over the cheapest ready provider **of the same model**, ignoring
   providers excluded by the routing filters. A cheaper provider of a
   *different* model never moves the pin — that is what lets a `sort = quality`
   pool stay on its chosen model. A bigger gap moves the session and rewrites
   the pin (the decision records `replaced_why: "price_moved"`).
6. **Observability.** The request log and the per-request attempts join
   `offerings.route`, so the console names the provider that actually served a
   request (e.g. `openrouter · azure`) next to the credential, and
   `GET /api/logs?route=<slug>` narrows the log to one upstream provider. D64
   already names the provider row; D71 adds the route that the row does not
   distinguish.

**Why:** without the provider pin, the price we score is not the price that
runs — OpenRouter would pick a provider itself. Storing the fragment instead of
hard-coding `provider.order` in the request builder keeps the hot path generic
for other routers. The two axes are separate because quality is constant across
a model's providers: a combo that ranks models by quality still wants the
cheapest (or fastest) provider of the chosen model, which a single weight
vector cannot express.

**Migration numbers.** The work ships as `0028_offering_routes.sql` (the
offerings rebuild), `0029_combo_pool_ordering.sql` (the combo columns, provider
selection, and stickiness tolerance), and `0030_combo_sort_chain.sql` (the two
tie-break axes). `main` owns 22–27 (D65–D70), so the branch's earlier numbering
— 21 through 24 — cannot be reused. Because nothing was released, no repair
ships in the binary: a database that already carries this schema without
recording these files is aligned once with SQL — drop `pool_sort`,
`provider_selection`, `sticky_price_tolerance_pct`, `sort_2`, and `sort_3` from
`combo_models` — and the next start applies 0028–0030 itself. 0028 rebuilds
`offerings`, so saved `route` values are lost in that pass.


### D72. Bound `decision_json` instead of storing every considered candidate

**Decision (2026-12-04):** A `pool = all` request considers every enabled
offering in the catalog, which can reach thousands of rows, so the stored
decision keeps a bounded, useful subset instead of the full array:

- **Kept rows.** The chosen candidate is unconditional. Attempted candidates,
  the leading 10 ranked candidates, and up to 5 rows per filter outcome fill
  the remaining space in a 40-row budget; attempted rows that do not fit are
  counted like any other omitted row.
- **Omitted counts.** Every candidate not kept is counted under `omitted` by
  its outcome string — the bare `PoolReason` token a catalog pool writes, e.g.
  `{"not_tried": 812, "context": 96}`. `candidates.len()` plus the sum of the
  counts equals the total considered.
- **Byte cap.** The serialized decision is capped at 64 KiB. Once the kept rows
  exceed it, samples and ranked rows are dropped from the tail and join
  `omitted`; then every remaining explanation is shortened (2,000, 400, then 80
  characters) before an attempted row is given up. Only the chosen row is never
  dropped. The free-text `reason` names at most 10 failures and is cut to
  4 KiB, and a final pass trims it further if the record is still over.
  `truncated: true` marks any of these fallbacks.
- **Plain models.** A decision without a combo skips the row budget entirely,
  so a plain model and all its provider routes keep the complete list; the
  byte cap still applies.

The admin panel renders the kept rows and one summary line for the counts; it
does not page omitted rows because they are not stored. `omitted` and
`truncated` are optional in the wire types so rows written before this change
keep rendering. `GET /api/logs` and the SSE frames still omit
`decision_json`; the lazy decision endpoint returns the bounded record.

**Why:** the full array grew with the catalog while `request_logs` has no
retention, so one column could dominate the database. The operator's real
questions — which candidate served, what failed, and why the neighbours were
not chosen — fit in 40 rows. Recording the omitted counts keeps the total
honest. The byte cap stops one pathological pool from recreating the problem
after the row budget.

**Consequences, accepted deliberately:** the exact tail of a catalog pool can
no longer be recovered from the log; a filter reason with more than 5 excluded
candidates shows a representative sample plus a count; during a mass outage,
attempted rows past the 40-row budget are counted instead of stored, and rows
inside it are kept while their explanations shrink, so an attempt is lost only
when even 80-character explanations cannot fit; `reason` names ten failures and
summarizes the rest; and the cap can shorten explanation text. A full capture
for debugging would need a separate opt-in, and retention/pruning of
`request_logs` remains its own work.

### D73. One visibility rule for `GET /v1/models` and the console list

**Decision (2026-12-05):** `GET /v1/models` and the console's "Available
models" page are built by one function,
[`crate::listing::list_for`](../../server/src/listing.rs). It reuses the request
path's own candidates: the serving predicate (enabled provider, offering, and
model; route not removed), the aggregate-superseding rule
([`drop_superseded_aggregates`](../../server/src/chat.rs)), and the
credential-aware grant filter. Combos join the same list when at least one of
their effective members passes that same credential-aware verdict.

- **Credentials are part of the verdict.** The earlier listing evaluated
  grants with no credential id and deferred credentials to the request path.
  An `allow` on a credential therefore served requests but never appeared in
  the listing. The listing now asks the same question the router asks: a
  candidate is usable when the model/offering and **one of its credentials**
  pass. An offering with no credential at all is judged on its model and
  offering alone, exactly as the request path does; the missing credential is
  a provider-setup failure, not an access decision.
- **One entry per callable id.** Several offerings can share
  `upstream_model_id` (OpenRouter routes, D71). They are merged into one entry
  so the list never repeats an `id`: limits take the widest value a route
  offers, modalities are united, and a price or reasoning claim is reported
  only when every route agrees.
- **Three identifiers call one model.** The request path accepts an
  offering's `upstream_model_id`, the catalog row's internal `models.id` (what
  grants, token caps, and the admin pages store), and `canonical_name` without
  case sensitivity (D60). The listing advertises `upstream_model_id`; the
  console copies that exact value.
- **Every role may read the listing.** `GET /v1/models` accepts a session
  cookie of any role in addition to an API key. The chat data plane keeps its
  rule: a non-admin session still needs an API key. The console route
  `/available-models` is visible to every account and shows the same list with
  a copy button.

**Why:** the same catalog facts had three readers — the router, the listing,
and the admin access map — and the listing had drifted. A model could answer a
request and be missing from `/v1/models`, a combo could work while being
invisible, and copying the internal id from the admin pages produced
`404 model_not_found` even though a combo routed to the same weights. The
single function removes that class of drift, not just the three reported
symptoms.

**Consequences, accepted deliberately:** the listing is no longer "every
enabled offering"; it is "what this caller can use", so an offering whose every
credential is denied is absent, as are offerings the router drops. An offering
with no credential remains listed (its failure is a provider-setup issue). A
model-level or offering-level `allow` still opens every credential of the
pair, as before.
Merging route entries means a caller reads one set of limits for a callable id;
the router still filters context and modalities per route. The console page is
read-only: it grants nothing, and the ids it shows are exactly the strings
`/v1/chat/completions` accepts **for the account**; a key with its own grant
rows may narrow that list further (D59).

### D74. The access map is server-computed from the request path's candidates

**Decision (2026-12-05):** `GET /api/access-map` is the only source of the
admin access graph. It resolves each account through
[`chat::available_candidates`](../../server/src/chat.rs) — the same serving
predicate, aggregate-superseding rule, and credential-aware grant filter as the
request path — and takes the deciding rule from
[`Grants::account_verdict`](../../server/src/access.rs). The access-map page and
the per-user drawer graph render that response; the TypeScript copy,
`access-model.ts`, is removed. `?user_id=` narrows the response to one account
for the drawer.

**Why:** the browser reconstruction had already drifted from the server: it
filtered disabled offerings/models/providers but not `route_removed_at`, and it
did not apply `drop_superseded_aggregates`. The graph could therefore show an
edge through a route the router never uses, or through a grant on the aggregate
the router drops. Both are `403`/`404` on the real request. A second copy of D9
also meant every future access change had to be made twice.

**Consequences, accepted deliberately:** the map is account-level (D9/D59): API
key grants are not consulted, because the question is what the account can
reach and a key may still narrow it. An offering with no credential produces no
edge, since the graph is explicitly "through which credential". A model the
listing still advertises because its offering has no credential therefore
appears here with no edge: the listing answers "may this account use it by
grant", the graph answers "through which credential", and a provider with no
credential cannot serve. The endpoint is admin-only and computes one account at
a time, so its cost is proportional to users × catalog; that is acceptable for
the admin surface and keeps one implementation instead of a faster second one.

### D75. On-demand ACME HTTP-01 listener keeps port 80 free

**Decision (2026-12-07):** `GATEWAY_HTTP01_ON_DEMAND=1` amends the port-80 rule
of D54: the gateway binds the HTTP-01 listener on port 80 only while an
issuance or renewal attempt runs and releases it when the attempt ends, whether
the provider succeeded or failed. A start with a usable stored certificate
never binds port 80; a renewal attempt reopens it 30 days before expiry.
Without the variable the listener stays bound for the process lifetime,
serving challenges and the `308` HTTP→HTTPS redirect.

**Why:** an operator can need port 80 for another service on the same host, and
a listener that is needed for seconds per challenge should not reserve the port
for weeks. The default stays because the redirect and a renewal inside the
window both depend on the listener.

**Consequences:** with the variable set there is no HTTP→HTTPS redirect while
the listener is closed. A port-80 bind failure at renewal is retried hourly
like any other issuance failure. A still-valid stored certificate is served
while a renewal attempt runs or after it fails, with or without the variable, so
HTTPS survives until the certificate expires. The process must hold
`CAP_NET_BIND_SERVICE` for its whole lifetime because it binds port 80 again at
each renewal; socket activation, and wrappers that drop the capability after
startup, do not work with this mode.

### D76. Usage is attributed to the serving credential

**Decision (2026-12-08):** settlement writes the served credential id to
`usage_events.credential_id` (in addition to `request_logs.credential_id`) and
`usage_daily` keys on `(day, user_id, offering_id, credential_id)`; the admin
report accepts `group_by=credential`. A missing credential — a pre-send refusal
or a deleted credential — is the `''` bucket, like a deleted user or offering.
The offering grouping returns the model, provider, and route joined from the
catalog, so the console renders names instead of an offering id.

**Why:** token spend and provider cost belong to the credential that opened the
upstream account; with several keys for one provider, the offering total cannot
answer which key spent the money. Deriving the report from
`usage_events`-joined-`request_logs` instead of extending the rollup would
make day filtering disagree with `usage_daily`, because only the rebuild knows
`GATEWAY_TIMEZONE`.

**Consequences:** migration `1006` rebuilds `usage_daily`; existing rows keep
`credential_id = ''` until a rebuild re-derives them, and history written
before this decision stays in that bucket because the old `usage_events` rows
have no credential. A credential delete sets the ledger id to NULL through the
foreign key; the rollup keeps the old id until its next rebuild, and both
states keep the spend in the totals. `usage_daily` deliberately has no foreign
key on `credential_id`, since `ON DELETE SET NULL` cannot coexist with the `''`
sentinel. The admin group row stays one flat struct; each grouping sets only
its own key fields, so the API and the console keep one row shape instead of a
tagged union.

### D77. The gateway serves an Anthropic-compatible inbound surface, not a native Anthropic provider

**Decision (2026-12-09):** `POST /v1/messages` and
`POST /v1/messages/count_tokens` accept the Anthropic Messages wire format and
translate it to the existing OpenAI-shaped internal request. The outbound
provider wire stays OpenAI. The translation lives in
`pareto-core/src/protocol/anthropic/`, outside the routing, budget, breaker,
settlement and logging code.

**Why:** Claude Code and the official SDKs speak that format, and the whole
pipeline already consumes one internal request shape, so an inbound adapter
adds a protocol without a second routing or accounting path. See
[`docs/specs/anthropic-compat.md`](../specs/anthropic-compat.md).

**Consequence:** extended thinking, prompt caching, documents, server tools and
exact Anthropic tokenization are not modeled. A native Anthropic *upstream*
later needs an outbound adapter at the `pareto-core/src/upstream/` seam, and
full fidelity across both sides would then require a typed canonical request
instead of today's OpenAI-shaped one. The surface is documented in the spec and
the README, not in `/openapi.json`.

### D78. Model aliases are global, access-filtered names for a model or combo

**Decision (2026-12-09):** one `model_aliases` table holds an operator-chosen
name, a target (`upstream_model_id`, `models.id`, `canonical_name`, or
`combo:<name>`), and an enabled flag. An enabled alias replaces `model` before
normal resolution on both `/v1/chat/completions` and `/v1/messages`. Names are
unique case-insensitively and may not shadow a currently callable id. A broken
target answers `404 model_not_found` naming the alias and the target. Aliases
appear in `GET /v1/models` as additional entries carrying `alias_of`, filtered
by the target's visibility, and they create no grant rows.

**Why:** operators want stable public names such as `claude-sonnet-4-5` or
`gpt-5-codex` while the catalog keeps provider ids and one model can be served
by several providers; protocol-scoped aliases would give one name two meanings
and duplicate the admin surface. Access and spend stay keyed to the target, so
an alias cannot widen access.

**Consequence:** the listing can contain more entries than the catalog has
models, and disabling or deleting a target can break an alias — visible as the
explicit 404 rather than a silent fallback. The admin plane gains an alias CRUD
surface and the console a page; see
[`docs/specs/anthropic-compat.md`](../specs/anthropic-compat.md).

**Amended 2026-12-09:** a discovery that later creates a callable id equal to an
alias name hides that alias from `GET /v1/models`; the real id keeps the entry,
so the list never repeats an `id`. The request path still resolves the alias
first until the operator renames or removes it.

### D79. Provider-reported cost is stored beside the computed cost

**Decision (2026-12-09):** `usage_events.reported_cost_usd` keeps the provider's own cost for a request when it reports one (OpenRouter's `usage.cost`, USD credits); `usage_daily` rolls it up as `reported_cost_usd` plus `reported_cost_requests`, and only rows with a value add to the sum. `cost_usd` stays the number budgets, token caps and routing use. `GET /api/usage` exposes the two counters; `GET /api/usage/me` and the dashboard do not. A missing value is `NULL` and renders `—`, never `$0.00`. The columns land in the engine migration range (`1004`) because `0001`–`0032` and the `1001` baseline are frozen (ADR 0008).

**Why:** our cost is only as good as the synced `prices` row; a stale or missing row leaves the ledger unpriced or understated and there was no second number to check. OpenRouter already returns what it charged. It cannot drive enforcement: most providers omit it, so switching budgets to it would leave those providers unenforced. Keeping it observational answers "did our price drift?" without changing what is billed.

**Consequence:** old ledger rows read `NULL`; pre-`1004` rollup rows already read zero reported requests (the column defaults to 0), so the admin totals show `—` without a rebuild. A rebuild only heals rows written by an older binary during a downgrade window, which leaves the reported values in `usage_events` but not in `usage_daily`. The Logs row shows both numbers and their signed delta; there is no aggregate delta because the two sums cover different subsets. `usage.cost_details` and per-provider cost breakdowns remain out of scope.

### D80. Aliases can be personal; global names remain

**Decision (2026-12-10):** `model_aliases.owner_subject` (engine migration `1005`) holds the host's opaque subject id; `NULL` is a global alias. A personal alias belongs to one subject and is resolved before a global alias, then the normal model lookup; a disabled one falls through. A personal alias may reuse a callable id, a global name, or another subject's name; a global alias keeps D78's no-shadow rule. A personal alias's target must be visible to its owner through the account's grants at write time. `GET /v1/models` lists the caller's own aliases and then the globals, removes the real entry a personal alias shadows, and keeps the global later-discovery rule. The `/api/aliases` surface is session-wide: an administrator sees all and may create, edit or delete any row; a user sees and edits only their own plus read-only globals. The console's Aliases page is available to every session and shows a scope column.

**Why:** users need their own public names for the models and combos they can use, and a personal name may deliberately differ from the catalog id; D78's single global namespace forced every override through an administrator. Scoping by owner keeps one name meaningful per caller, while the global namespace stays predictable for shared clients.

**Consequence:** the same name can resolve to different targets for different callers by design; a personal alias that shadows a callable id hides that id for its owner, and revoking the target's grants later makes the alias answer `403` rather than falling back to the global; the real id stays hidden from that owner's listing. Global aliases keep the old write-time restrictions and the later-discovery hiding rule. `1003` is changed only by the new `1005` migration.

### D81. `pareto-acme` issues certificates through a webroot when a proxy owns port 80

**Decision (2026-12-14):** a second binary in the gateway crate, `pareto-acme`, uses the existing `AcmeProvider` and `CertStore` to issue or renew one domain. It publishes the HTTP-01 key authorization as `<GATEWAY_HTTP01_WEBROOT>/.well-known/acme-challenge/<token>` instead of binding port 80, writes `<data>/tls/fullchain.pem` and `privkey.pem`, and exits after one decision: obtain when nothing is stored, renew inside the 30-day margin, otherwise report the expiry. The reverse proxy serves the challenge path and reloads when the files change. The gateway's own listener, `GATEWAY_HTTP01_ON_DEMAND`, and its HTTPS server are unchanged.

**Why:** on a host where nginx owns ports 80 and 443, the gateway cannot bind 80 and a second ACME client would duplicate account, order, and renewal logic. A webroot token needs no port, no privilege beyond writing the document root, and no change to the running service; the certificate still comes from the code that already serves the gateway.

**Consequence:** issuance becomes an operator-scheduled command, so the timer and the reload hook are deployment concerns, and a failed run leaves the previous certificate in place for the next attempt. A host must not both serve the webroot and let the gateway bind port 80 for the same domain. The direct-serving path in D54/D75 stays the default for a gateway that owns its ports.

### D82. A provider may name its reported cost `usage.cost_usd`

**Decision (2026-12-15):** `usage_from_json` reads the reported cost from `usage.cost` (OpenRouter, D79) and, when that key is absent or invalid, from `usage.cost_usd` (martllm). `usage.cost` wins when both are present. Both pass the same non-negative, finite filter: a string, null or negative value leaves the value `NULL`.

**Why:** martllm is an OpenAI-compatible upstream that returns `usage.cost_usd` in the completion body. The parser only knew OpenRouter's key, so every martllm request stored `NULL`: 423 events and 0 reported on the production host, while the same amount was present in the response. The value means the same thing and is already observational only.

**Consequence:** new martllm requests gain a reported cost; existing rows stay `NULL` because response bodies are not stored, so there is no backfill. No schema change; `cost_usd` still drives budgets, token caps and routing.

### D83. The sample endpoint returns the whole document, not a byte-truncated one

**Decision (2026-12-16):** `POST /api/providers/{id}/connectors/{kind}/sample` returns the fetched body in full. The only bound was the existing fetch limit (`MAX_RESPONSE_BYTES`), which counts upstream bytes. The 200 KiB `SAMPLE_LIMIT_BYTES`, `truncate_sample`, and the `truncated` field of `SampleView` are removed. An upstream document over the cap still fails the fetch and no sample is shown. **Amended by D87:** the cap is no longer one flat 1 MiB; it follows the connector kind.

**Why:** a cut at a fixed byte offset lands mid-string or mid-array, so the response is not a JSON document and the dialog's tree cannot parse it; the operator sees "The response is not valid JSON" for a catalog the fetcher and the price preview both read without trouble. Catalog documents grow with the number of models, so the failure arrives at a plausible size: several hundred entries. The 200 KiB cap only existed to keep a large payload out of the browser, and the fetch cap already does that.

**Consequence:** the JSON response is larger than the fetch cap, because `body` is a string field and every quote and backslash in the document is escaped again: a catalog at the cap measured 1.12x its upstream size, and a document of heavily escaped strings can approach 2x. Nothing caps the escaped response at 1 MiB, so anything sizing a buffer to the sample response must size it to roughly twice the cap. The tree also flattens every node it expands by default, so a catalog at the cap renders tens of thousands of rows (48,553 for an OpenRouter-shaped one); it stays responsive at about 0.3 s inside a scrolling container, and a smaller default expansion depth would be a separate change. A document that previously arrived truncated and unparseable now arrives whole. `truncated` disappears from the wire; the web console's `@if` simply never fires, but a non-JavaScript consumer that asserts the field exists (`required` in a schema, an exact-value check in a test) has to drop it when it moves to this rev.

### D84. An image inside a `tool_result` is hoisted, not rejected

**Decision (2026-12-16):** the Anthropic translation keeps `tool_result` text in the OpenAI tool message and moves each `image` block out of the result into the user message that follows the tool messages, as an `image_url` part; hoisted images keep result order and come first in that message. A result with no text keeps `content: ""`. `document` and every other block type inside a `tool_result` still answer `400 unsupported_content`.

**Why:** Claude Code's file-reading tool returns an image block for an image file, and an MCP tool can return one too, so the documented rejection turned an ordinary "read the screenshot" turn into a hard 400 the client cannot recover from. Dropping the image would answer the tool call with nothing the model can see, and the OpenAI tool message content is a string, so the image has no place inside it.

**Consequence:** the image no longer travels with its `tool_call_id`; the link to its result is positional, and a client that puts one of its own images before a `tool_result` receives it after that result's images. An image-only result leaves an empty tool `content`, which a strict upstream may refuse — a live-check item in `docs/live-verification.md`, not something the fixtures prove.

### D85. A dated benchmark hint attaches to its own build before the family

**Decision (2026-12-23):** the benchmark matcher (D38) gains a **snapshot**
identity ahead of the family identity. When a hint ends with a date/build
stamp, that stamp is read as `MMDD` — the last four digits of a four-to-eight
digit token, or month and day of a dashed `-YYYY-MM-DD` — and the hint
resolves, in order, to: catalog rows of that snapshot plus the catalog rows of
the same family that carry **no** build stamp; then the exact full id united
with the family (every dated snapshot of the name, every provider spelling);
then a unique hyphen-boundary suffix of the family. A hint with no stamp has no
snapshot and resolves exactly as D38 described. The family key itself is
unchanged, so a hint without a stamp still attaches to every build.

The snapshot key keeps two things. It keeps the offering tag, because
`-free`/`-batch` are separate offerings (D60) and dropping the tag would put a
dated free row onto the paid model. It emits both the vendor-kept and the
vendor-stripped stem, because `normalize_model_key` collapses the path and
hyphen vendor shapes into one string and the snapshot must meet either.

**Why:** live data on 2026-12-23 shows Arena publishing two rows for one name:
`DeepSeek-V4.1-Flash-20261214 (Max)` at Elo 1705.3 (rank 19) and
`DeepSeek-V4.1-Flash-20261017 (Max)` at 1656.7 (rank 32), both `overall`, and
the catalog holding both builds as separate models at different prices
(`deepseek/deepseek-v4.1-flash-1214` at $0.019/$0.13 per M against
`…-1017` at $0.098/$0.294). D38 made both hints attach to every row of the
family, and `resolve` kept only the better rank, so the weaker, dearer build
was scored with the stronger build's number — and `quality` carries weight
0.30 in the default routing preset. The stamp two sources spell `1214` and
`20261214` is the same build, which is why the key keeps `MMDD` and drops the
year; keeping the full token would leave the Arena row unmatched instead.

**Consequences, accepted deliberately:** two builds of one name now keep
separate benchmark rows, so `matched` grows by one per additional build
(fixture `matching_live_shapes`: 11 → 13 with the offering-tag and unstamped
cases); an unstamped hint still gives every build the same score, and a dated
hint still reaches an unstamped row of its family, because that row does not
claim to be one build — dropping it would silently take its score away and the
writer would never replace the stale row; a build the catalog does not hold
falls back to the family rather than being skipped, because the score still
belongs to that model family; the year is dropped, so two builds of one name
that share month and day in different years would share a score again (no live
source publishes that today, and keeping the year would leave the catalog's
four-digit spelling unable to match the leaderboard's eight-digit one); and a
hint stamped with a **version** part of four or more digits would be read as a
date — no live source publishes one today, and the fallback keeps it on the
family when the snapshot matches no row. Nothing changes for a write:
`catalog_identity` and `CatalogIndex::resolve` already kept builds apart and
are not touched.

### D86. "Test this offering" is one real, tiny completion per (offering, credential)

**Decision (2026-12-23):** `POST /api/offerings/{id}/test` sends one
non-streaming chat completion straight to the offering's upstream with a
credential the admin picks, using the existing `UpstreamCall` (same header
merge and default bearer as the data plane) and the same body builder, so the
offering's `routing_json` fragment (D71) is merged exactly as production
merges it. Without that, an offering pinned to one OpenRouter upstream
provider would be tested through OpenRouter's default routing, and the verdict
would describe a different call than the one real traffic makes. The prompt is
fixed, the output cap is 16 tokens, and the whole probe has a 20 s deadline.
The outcome is recorded once per (offering, credential) pair in
`offering_tests` (engine migration `1007`). A success requires a parseable
OpenAI-compatible body with at least one choice and non-empty text; HTTP 200
alone is a failure.

The Models page carries the verdict on each row without opening a dialog: green
when every tested pair of the row passed, red when every one failed, an amber
`passed/total` count when they disagree, and nothing when the row was never
tested. Clicking it opens a drawer listing every offering × credential of the
model with its last result and a Run test action. The counts ride in the
existing overview payload (one grouped subquery, no extra request); the drawer
reads `GET /api/models/{id}/tests` only when it opens.

**Why:** the existing credential "Test" action probes `GET /models` (or the
health connector), which proves the key authenticates but says nothing about
whether the chosen model answers through that key. Routing, grants, and
credential selection must not decide the answer, so the probe bypasses them.
The row count matters because one provider can carry several credentials whose
outcomes differ; a single green dot would hide that.

**Consequences, accepted deliberately:** the test costs provider money, which
is why it is admin-only and cap-bounded; the UI states the cost before running
it. It does not feed the breaker, telemetry, or usage, so a manual probe can
never punish or reward an offering's routing scores. Only the last result per
pair is kept, and the generated answer is never stored. A credential from
another provider is a `400`, not a silent mismatch. The row icon counts pairs,
not providers, so "2/3" means two of three tested pairs passed. A test run
inside the dialog panel does not change a row icon until the next overview read
(page load, filter change, or drawer close); that is accepted in exchange for
never polling.

### D87. A connector fetch budget follows the kind; a catalog gets room for a model list

**Decision (2026-12-24):** `FetchLimits::for_kind` gives each connector kind its own time and size budget, and `fetch_document` takes it instead of a bare timeout. A `catalog` fetch gets 120 s and a 64 MiB body cap (`CATALOG_TIMEOUT`, `MAX_RESPONSE_BYTES`); `balance` and `health` keep 15 s and a 1 MiB cap (`FETCH_TIMEOUT`, `SMALL_RESPONSE_BYTES`). `FetchError::Timeout` and `FetchError::TooLarge` carry the budget that applied, so the message reports the real number instead of a hard-coded 15 s / 1 MiB.

**Why:** one flat 1 MiB cap made the sample fail with `body: the response exceeds the 1 MiB cap` for a catalog the price refresh read fine. A model list is a whole document that grows with the provider's catalogue: OpenRouter measured 984,863 bytes and models.dev 7,457,015 bytes on 2026-12-24, so OpenRouter sat at 94% of the cap and any catalog past it broke both the sample and the background refresh. Every other whole-document fetch in this crate (`catalog::registry`, `benchmark_sync`, `pricing::openrouter`) already allows 64 MiB; the connector cap was the outlier. Raising the cap alone was not enough: the 15 s budget is a total deadline from connect to the last body byte, so a multi-megabyte catalog on a ~350 KB/s link (~20 s for 7 MB) would fail on time instead. The two small-document kinds keep the tight budget because a balance or health payload is a few KiB and a slow answer there is worth retrying on the next tick.

**Consequence:** a fetch can now hold up to 64 MiB of body plus the lossy-decoded `String`, and the sample endpoint escapes it into a JSON response that can approach twice that, so the browser may receive and parse well over 100 MiB for a catalog at the cap. The dialog's tree expands the first six levels by default, which for OpenRouter's payload is 48,214 rows and for a 7 MB models.dev-shaped document would be hundreds of thousands; expansion depth is the lever if a real catalog makes the dialog slow, and that is a separate change. A hung catalog request now occupies its worker for up to 120 s instead of 15 s; the sweeps are sequential per provider, so a stuck provider delays the providers after it, not the gateway. Nothing in the composed request changes; a non-JavaScript consumer that matched on the exact `1 MiB` / `15 seconds` error text has to read the new per-kind number.

### D88. A provider can map its reported cost in Provider setup

**Decision (2026-12-25):** a provider row carries an optional reported-cost mapping (`providers.reported_cost_json`, engine migration `1008`, `ReportedCostConfig`): `request_headers` are sent on every inference call to that provider at the lowest header precedence (credential and offering headers win on a name conflict); `paths` are ordered numeric expressions evaluated against the buffered response body or every SSE `data:` payload, where the first non-negative, finite value found wins on a payload (a numeric string is accepted) and a later payload replaces an earlier value; `strip_paths` are lone paths marking SSE frames the gateway consumes but does not forward. A payload with a non-null value at any strip path is withheld from the forwarded stream, together with the separator of an event it opens; its payload is still inspected for cost and is not a protocol error. The mapping is edited on a "Reported cost" tab of Provider setup and stored through `POST /api/providers` and `PATCH /api/providers/{id}` (an empty mapping clears the column to `NULL`). Without a mapping the built-in `usage.cost` / `usage.cost_usd` parser (D79/D82) runs unchanged; with one, configured paths take precedence and a cost-only frame adds its amount beside the counts of the `usage` frame. The extracted value stays observational in `reported_cost_usd`, never `cost_usd`.

**Why:** some OpenAI-compatible upstreams report no cost in streaming responses unless the request carries an opt-in header, and then send the amount as a separate final SSE frame that carries no `usage` and no `choices`. Hardcoding one upstream's shape would not cover the next one, so the mapping is configuration rather than code.

**Consequence:** an OpenAI-compatible client of `/v1/chat/completions` never receives the withheld frames, while an Anthropic `/v1/messages` client is unaffected either way because the translator already ignores frames without `choices`. `request_headers` values are plain configuration (not sealed like credential headers) and are returned by the provider read endpoints as stored. A mapping header or path list is validated on write (reserved headers and control characters refused, at most 16 cost paths and 16 strip paths) and re-compiled on each request from the provider row; invalid stored data is logged and ignored in favour of the built-in parser. Existing usage rows stay `NULL`; there is no backfill.

## Open questions

1. **Where does the money actually come from?** Team-paid central account, or
   per-user keys with individual billing? This changes whether budgets are soft
   alarms or hard gates.
2. **Should prompts be stored?** Default no. If yes: retention, encryption, and
   who may read them.
3. **Which providers are needed on day one?** Pick the five that cover real
   usage; provider breadth is the main cost driver.
4. **Is reselling access a goal?** If yes, provider terms and invoicing change
   the design early.
5. **How strict is "cheapest"?** Price can be 10x different for the same model
   with different quantization or uptime. Is degradation acceptable?
6. **Budget boundary timezone** and week start.
7. **Quality source:** is a paid Artificial Analysis subscription acceptable, or
   only free LMArena data?
8. **Deployment target:** one VM, a NAS, or Kubernetes? Affects packaging and
   metrics.
9. **Do users bring their own provider keys?** If yes, credential ownership and
   spend attribution change.
10. **SSO later?** If the team already has an identity provider, OIDC may beat
    local passwords even for v1.

## Risks

| Risk                                            | Impact                        | Mitigation                                                |
| ----------------------------------------------- | ----------------------------- | --------------------------------------------------------- |
| Provider prices and model IDs change constantly | Wrong routing, wrong bills    | Provenance, staleness limits, manual overrides, sync jobs |
| Benchmarks are noisy and model-level            | Misleading "best"             | Confidence weighting, show source and date, allow weights |
| Speed telemetry is sparse at first              | Bad decisions                 | Neutral default, minimum sample count, explore/exploit    |
| Budget races                                    | Overspend                     | Reservations + reconciler                                 |
| Streaming failover complexity                   | Hangs, duplicate output       | Strict "no failover after first byte" rule                |
| Secret leakage                                  | Compromised upstream accounts | Encryption at rest, hashing, redaction, audit             |
| Scope creep toward OmniRoute                    | Never ships                   | Fixed P0/P1 list, explicit non-goals                      |

## Next actions

1. Free disk space and move this research log into `docs/research/`.
2. Answer the open questions above, starting with money flow and day-one
   providers.
3. Write a one-page API contract for `/v1/chat/completions` behaviour, including
   streaming and error shapes.
4. Sketch the SQLite schema and the routing formula in a design doc, then build
   the P0 skeleton.
5. Pick five providers and convert their OmniRoute registry entries into the new
   declarative format with attribution.

