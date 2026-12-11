# Handoff — where the project stands

Read this first in a new session, then `AGENTS.md`, then `PLAN.md`. Everything
here is dated or tied to a commit; when it drifts, fix it in the same change
that causes the drift.

Last updated: 2026-12-11, commit `ecb68e6` (the `v0.2.0` release commit follows it).

## What this is

A self-hosted AI gateway: one Rust binary (with the Angular console embedded)
in front of several OpenAI-compatible providers, with price/speed/quality-driven
routing, fallbacks, per-user budgets, and admin reporting. Trunk-based
development; `main` is protected and CI-gated (see `CONTRIBUTING.md`).

## State

| Area | Status |
| --- | --- |
| Backend | A Cargo workspace: `pareto-core` (engine) and `pareto-gateway` (HTTP host), [ADR 0008](adr/0008-core-gateway-split.md). 38 migrations in three ranges: `0001`–`0032` gateway (frozen), `1001`+ engine (five files), `5001` forward |
| Tests | `just check` green on 2026-12-11: 858 Rust tests (439 core, 411 gateway, 8 across two integration suites) and 536 console tests in 62 files |
| Console | 23 primitives, indented Sass, light/dark, `/styleguide` |
| Auth | sessions + CSRF, Argon2id (login ~113 ms), zero-config setup wizard, setup/unprotected/protected modes (D39/D40), `just reset-password` for a locked-out administrator (D56) |
| Access | users, API keys (hashed, shown once), the model × credential triad with wildcard and pair rows (D74), key inheritance (D59), budgets and token caps with hard stop, usage/logs/audit, dashboard, per-user drawer |
| Routing | weighted scoring with explanations, mix price profiles (D34), rule combos + stickiness + preview (D35), price-class and capability filters (D66/D69), breaker panel |
| Providers | presets, model discovery, price/balance/health connectors as numeric expressions (D42/D70), OpenRouter per-provider routes (D71), SSRF guards |
| Inbound | OpenAI-compatible `/v1/*` plus the Anthropic-compatible `/v1/messages` and `/v1/messages/count_tokens` (D77); global and personal aliases (D78/D80) |
| Money | hard-stop budgets, provider-reported cost beside the computed one (D79), spend attributed to the serving credential (D76) |
| Pricing | manual > provider_api > OpenRouter; variable prices (`-1` sentinel) never ranked |
| TLS | automatic Let's Encrypt for a public domain, HTTP→HTTPS, on-demand HTTP-01 listener that frees port 80 (D54/D75) |
| Packaging | single binary, upx-compressed; Tauri desktop (Linux+Windows in CI); AUR packages; server binaries and installers published by GitHub Actions |
| CI | `ci.yml` (web, rust, gateway, release) and `desktop.yml` on GitHub; `main` requires Web+Rust checks |

Repositories: GitHub `mohamadkhani/pareto-ai` is canonical (CI, releases); the
Gitea remote is a mirror.

## Releases

| Tag | Date | Notes |
| --- | --- | --- |
| `v0.2.0` | 2026-12-11 | [`release-notes/v0.2.0.md`](release-notes/v0.2.0.md) — access grants reset (`5001`), keys inherit their owner's access, Anthropic surface, aliases, cost reporting |
| `v0.1.3` … `v0.1.0` | 2026-11-18 | no release body; the commits are the record |

The `release` job in `ci.yml` uses `docs/release-notes/<tag>.md` as the GitHub
Release body, so a tag without that file publishes a one-line placeholder.

## How to verify a change

```bash
just check      # Rust fmt/clippy/tests, api-only build, UI build/tests/Pretty
just verify     # what a release runs: `check` then the production binary
just build      # production binary with the console embedded
just dev        # gateway + Angular dev server
just bench      # SQLite/request-latency harness (release)
```

## Open items (tracked as GitHub issues)

| # | Item |
| --- | --- |
| 1 | [Enable macOS desktop builds in CI](https://github.com/mohamadkhani/pareto-ai/issues/1) |
| 2 | [Verify automatic TLS on a public domain](https://github.com/mohamadkhani/pareto-ai/issues/2) |
| 3 | [BenchmarkList: body decode fails from some hosts](https://github.com/mohamadkhani/pareto-ai/issues/3) |
| 4 | [Seal connector header values at rest](https://github.com/mohamadkhani/pareto-ai/issues/4) |
| 5 | [Currency support beyond USD](https://github.com/mohamadkhani/pareto-ai/issues/5) |
| 6 | [Add provider presets: Together, DeepInfra, Fireworks](https://github.com/mohamadkhani/pareto-ai/issues/6) |
| 7 | [Decide on a Sass formatter or stylelint](https://github.com/mohamadkhani/pareto-ai/issues/7) |
| 8 | [Docs drift sweep: PLAN and milestone log](https://github.com/mohamadkhani/pareto-ai/issues/8) |
| 25 | [Request logs: show tokens/second and the request's reasoning effort](https://github.com/mohamadkhani/pareto-ai/issues/25) |

Details, acceptance notes and constraints are in each issue; this page only
links them so the list cannot drift.

## Session hygiene

- Commit and push before ending; the next session starts from the repo, not from
  a conversation.
- Update this file and `docs/research/10-milestones.md` when a session changes
  state, and record design choices as the next numbered decision in
  `docs/research/05-decisions.md`.
- Never put secrets, provider keys or passwords in the repo or in this file. The
  local demo database (`./data` or `.data/`) is disposable and machine-local.
- Running services (gateway, `ng serve`) are not part of the repo; start them
  fresh.
