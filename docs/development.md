# Development

Building, running and checking the gateway from source. For installing and
using it, see the [README](../README.md).

## Workspace

```text
crates/pareto-core/      # engine: catalog, routing, upstream, chat, usage, pricing, events
crates/pareto-gateway/   # HTTP host: routes, auth, access, admin, TLS, startup
web/                     # Angular console, built into the gateway binary
desktop/                 # Tauri tray shell and the installers
```

`pareto-core` owns the SQLite schema. The gateway applies `0001`–`0032`,
`1001`+ and `5001`+; liria applies `1001`+ and its own `2001`+ range.

## Requirements

- Rust 1.99+ (stable), `just`
- Node 24+ and `pnpm` for the console

## Run from source

```bash
just setup          # pnpm install, once
just dev            # gateway + Angular dev server
```

That starts two processes:

| Process | Address | Notes |
| --- | --- | --- |
| gateway | `127.0.0.1:8081` | database in `./data`, migrations applied, credential master key generated; serves the UI embedded from the last `just ui-build` |
| Angular dev server | `http://localhost:4200` | hot reload; proxies `/api`, `/v1`, `/health` to the gateway |

Use `http://localhost:4200` while working on the console; Ctrl-C stops both
processes. `just dev --release` and other arguments go to `cargo run`. For a
backend-only run use `cargo run -p pareto-gateway`. The frontend alone:

```bash
cd web
pnpm install
pnpm start          # proxies the API to 127.0.0.1:8081
```

## Build

```bash
just build             # one binary: target/release/gateway
just build-api         # api-only binary (no embedded UI)
```

`just build` runs the Angular build first (pnpm), embeds it in the binary and
compresses the result with `upx`, so production is a single artifact.
`just build-api` skips both the UI and the compression. `just` lists every
recipe; `just check` is the full gate.

The Angular build lands in `web/dist/web/browser/` and is embedded by
`crates/pareto-core/src/static_files.rs`; the default-feature build fails
without it, so use `--no-default-features` for an api-only binary.

Size (release, `lto = "thin"`, `strip`; measured 2026-12-11 at `9c19eee`):

| Build | Command | Size |
| --- | --- | --- |
| with UI embedded, upx | `just build` | 10.39 MiB (10,896,004 B) |
| api-only, no upx | `just build-api` | 27.55 MiB (28,891,112 B) |

The console is about 0.9 MB of static assets; `upx` is what makes the shipped
single binary smaller on disk than the uncompressed api-only one. CI does not
run `upx`, so the published tarballs carry uncompressed binaries.

Serving rules: hashed assets (`main-<hash>.js`) are served with
`Cache-Control: immutable`, `index.html` with `no-store`, and any path without a
file extension falls back to `index.html` so Angular routes survive a reload.

## Checks

```bash
just check      # Rust fmt/clippy/tests, api-only build, UI build/tests/formatting
just verify     # `just check`, then the production binary
just bench      # SQLite and request-latency probe (release)
just load-test  # 200 concurrent streams against the stub upstream, memory bounded
just live-smoke # one real provider round trip; needs a key (docs/live-verification.md)
```

The console is styled with indented Sass (`.sass`, D53): the global entry is
`web/src/styles.sass` and every component has its own `.sass` file. No `.css`
file may exist under `web/src` — a Vitest guardrail fails if one appears.
Prettier cannot format the indented syntax and is not used for it; the Angular
build is the syntax check. See [`web/README.md`](../web/README.md).

## CI artifacts

`.github/workflows/ci.yml` builds both server binaries for Linux and Windows in
the `gateway` job. The version in the names comes from `[workspace.package]
version` in the root `Cargo.toml`:

| Artifact | Contents |
| --- | --- |
| `pareto-ai-<version>-linux-x86_64` (`.tar.gz`) | `pareto-gateway` (embedded UI), `pareto-gateway-api` (api-only), `LICENSE`, `README.md`, the systemd unit and its configuration |
| `pareto-ai-<version>-windows-x64` (`.zip`) | `pareto-gateway.exe` (embedded UI), `pareto-gateway-api.exe` (api-only), `LICENSE`, `README.md` |

Every run uploads them to the run's **Artifacts** section. They are attached to
the GitHub Release when the commit is tagged `v*`, together with the desktop
installers; the release job uses `docs/release-notes/<tag>.md` as the release
body. Packaging is described in [`desktop.md`](desktop.md).

## Dependencies and the cargo cache

`crates.io` is reachable (2026-11-17), so `cargo add` works normally. Every
recipe still passes `--offline` because `Cargo.lock` plus the local cache is
enough to build, which keeps the gate reproducible and network-free. Add a
dependency with one online `cargo add`, commit the updated lockfile, and the
offline gate keeps working.

## Conventions

`main` is always releasable and every change lands through a short-lived branch
and a pull request that passes CI. The workflow, branch names, commit format and
release process are in [`CONTRIBUTING.md`](../CONTRIBUTING.md); the engineering
rules are in [`AGENTS.md`](../AGENTS.md). Design decisions are numbered in
[`docs/research/05-decisions.md`](research/05-decisions.md) and the milestones in
[`PLAN.md`](../PLAN.md).
