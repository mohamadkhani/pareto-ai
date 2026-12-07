# Release note: core/gateway split (ADR 0008)

- Date: 2026-12-07
- ADR: [0008-core-gateway-split.md](../adr/0008-core-gateway-split.md)
- Plan: [SPLIT_PLAN.md](../../crates/pareto-core/SPLIT_PLAN.md)

## What changed

- `pareto-ai` is a Cargo workspace: `crates/pareto-core` is the engine and
  `crates/pareto-gateway` is the HTTP host.
- `pareto-core` owns catalog, routing, upstream adapters, the chat pipeline, raw
  usage, provider pricing, provider events, and the shared schema. It has no
  route, session, API-key, admin, TLS, or setup code.
- `pareto-gateway` owns routes, auth, users, API keys, access triad, setup,
  bootstrap, CLI, TLS, static files, and startup.
- `liria-console` depends on `pareto-core` only. It runs the engine in-process
  against one SQLite database that contains the engine schema plus liria's
  commercial tables.

## Migration ranges

| Range | Owner | Applied by |
| --- | --- | --- |
| `0001`–`0032` | gateway, frozen | gateway |
| `1001`+ | engine | gateway and liria |
| `5001`+ | gateway forward | gateway |
| `2001`–`2011` | liria commercial | liria |

A liria database contains engine tables and liria tables; it does not contain
the eight gateway auth/admin tables.

## Database action

1. Back up the database before starting the new binary.
2. `1001` is a no-op on a database that already applied `0001`–`0032`. It adds
   no data risk, but the upgrade is one-way: a pre-split binary refuses to start
   with `VersionMissing(1001)`.
3. `5001_access_triad` rebuilds `grants` and resets grant data. The access triad
   is the new rule: `deny` at any level wins; otherwise model and credential
   `allow`, or a `pair` allow, grants access.
4. Liria development databases created with `0001`–`0008` must be deleted and
   recreated. `ignore_missing` does not make the old versions adoptable.

## Verification

- pareto-ai: 407 core tests, 377 gateway tests, 517 web tests; `just check`
  passes.
- liria: 227 tests; a fresh database applies `1001` and `2001`–`2011`, and a
  second run is a no-op.
- A streamed chat settles one `usage_events` row and one `credit_ledger` row
  with the same request id; a replay does not double-charge.
