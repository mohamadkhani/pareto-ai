# pareto-ai

Self-hosted AI gateway for an internal team. One OpenAI-compatible endpoint in
front of several providers, with price/speed/quality-driven model selection,
fallback, per-user budgets, and admin oversight. The goals are speed, low
resource use, and stability — not feature breadth.

- Backend: Rust (axum + SQLite/WAL), one Cargo workspace.
- Frontend: Angular, built to static assets and served by the gateway.
- Plan: [`PLAN.md`](PLAN.md).
- Research log: [`docs/research/`](docs/research/README.md).

## What it does for a small team

Most gateways assume a platform team behind them. This one is built for the case
where one or two people run models for everyone else, so the default is "works
after one command" and every number the operators need is on screen.

- **One endpoint for every client.** OpenAI-compatible
  `/v1/chat/completions` plus Anthropic-compatible `/v1/messages`, so existing
  SDKs, scripts and coding agents switch by pointing a base URL and a key at it.
- **Cost and quality in the same table.** Benchmark sources are synced on a
  schedule and attached to the models they match, so the Models page sorts and
  filters by quality next to price — no spreadsheet, no second tool.
- **One blended price instead of a row of rates.** Input, output, cached-input,
  cache-write and reasoning rates fold into a single per-million figure for the
  token mix you actually use; the component rates stay one click away, so the
  number you compare is the number you pay.
- **Routing that reads like a policy.** A combo filters the catalog by blended
  price, minimum quality, context window and reasoning support, then picks a
  winner from your weights, with fallbacks and a recorded reason for every
  candidate that lost.
- **Budgets that stop, not warn.** Per-user and per-key budgets and token caps
  reserve before the request and settle after it, so one runaway client cannot
  spend a month of budget in an afternoon.
- **No stack to operate.** No compose file, no reverse proxy and no certbot: the
  binary serves the API and the console from one port, keeps its state in
  SQLite (WAL), and given a public domain obtains and renews its own TLS
  certificate.
- **Any provider, not only the known ones.** A provider is a base URL, a
  credential and an optional connector: a small JSON mapping says where prices,
  balance and health live, so a provider with its own response shape still lands
  in the catalog with its prices and balance.
- **Small enough to ignore.** Rust and SQLite/WAL: the single release binary is
  10.4 MiB, an idle gateway holds about 27 MiB of RSS, and there is no JVM, no
  sidecar container and no Redis process to run next to it.
- **Runs where the team is.** Linux and Windows builds, including a desktop
  shell that keeps the gateway in the system tray for machines that are not
  servers.

## Workspace

```text
crates/pareto-core/      # engine: catalog, routing, upstream, chat, usage, pricing, events
crates/pareto-gateway/   # HTTP host: routes, auth, access, admin, TLS, startup
```

`pareto-core` owns the SQLite schema. The gateway applies `0001`–`0032`,
`1001`+ and `5001`+; liria applies `1001`+ and its own `2001`+ range. The full
gate applies with `just check`.

## Requirements

- Rust 1.99+ (stable), `just`
- Node 24+ and `pnpm`

## Run

With no configuration at all:

```bash
just dev            # backend + Angular dev server; needs `just setup` once
```

That starts two processes:

| Process | Address | Notes |
| --- | --- | --- |
| gateway | `127.0.0.1:8081` | database in `./data`, migrations applied, credential master key generated; serves the UI embedded from the last `just ui-build` |
| Angular dev server | `http://localhost:4200` | hot reload; proxies `/api`, `/v1`, `/health` to the gateway |

Use `http://localhost:4200` while working on the console. Ctrl-C stops both
processes. `just dev --release` and other arguments go to `cargo run`. For a
backend-only run use `cargo run -p pareto-gateway`.

On the first visit the console opens the **setup wizard**: create the first
administrator, or choose "Skip for now — local only" to run without a password
on this machine. The choice is remembered; Settings can set a password later.

Serving the production binary is the same:

```bash
just build
./target/release/gateway
curl http://127.0.0.1:8081/health
```

### Start with no configuration

| What | Where it comes from |
| --- | --- |
| Listen address | `127.0.0.1:8081` (`GATEWAY_LISTEN` overrides) |
| Data | `./data/gateway.db`, created with migrations (`GATEWAY_DATA_DIR` overrides) |
| Credential master key | `GATEWAY_MASTER_KEY` when set; otherwise generated on first start into `./data/master.key` (mode `0600`) and reused. Only the path is logged. |
| First account | The setup wizard when no user exists (`GATEWAY_ADMIN_EMAIL` + `GATEWAY_ADMIN_PASSWORD` still create it non-interactively at startup) |
| TLS | Off on the loopback default. A public bind with `GATEWAY_PUBLIC_DOMAIN` obtains a certificate automatically (*HTTPS on a domain* below) |

Authentication modes:

| Mode | Meaning | How it ends |
| --- | --- | --- |
| `setup` | No account exists; only the wizard and login routes answer. | Create the first admin. |
| `unprotected` | Setup was explicitly skipped. `/api/*` and `/v1/*` act as a trusted local operator; sessions stay off. Account creation is blocked in this mode. | Set a password (wizard or Settings) — creates the first admin. |
| `protected` | At least one account exists; session auth and CSRF apply as usual. | — |

Exposure rule: binding a **non-loopback** address while in `setup` or
`unprotected` refuses to start, because every route would be reachable without
a password. Set `GATEWAY_ALLOW_PUBLIC_NO_AUTH=1` to start anyway (not
recommended); the console then shows a red banner until a password is set.
Loopback peers and desktop-wrapper origins (`tauri://localhost`,
`https://tauri.localhost`, `wails://...`) count as local for the wizard and the
banner. With the override, setup still has to be finished **locally** (or with
the `GATEWAY_ADMIN_*` shortcut): the wizard's writes are loopback-only, and a
cross-site `Origin` is refused so a random web page cannot claim the first
account.

### Locked out as the only admin

Password resets are an admin action (D2), so there is no email flow. If the last
admin has forgotten the password, reset it on the host that holds the database:

```bash
./target/release/gateway reset-password --email admin@example.com
# when the database has exactly one real account, the email can be omitted
# (the local-operator placeholder does not count):
./target/release/gateway reset-password --data-dir /srv/pareto/data
```

The command prompts for the new password twice (`stdin` provides one line when
it is not a terminal, for containers). It deletes the account's sessions,
revokes its live API keys, and forces a new password at the next sign-in (D56).
The password is never accepted as an argument, so the gateway's own command line
cannot leak it through `ps` or shell history. When stdin is a pipe, read the
value from a file or a secret mount: a literal such as `echo '…' | gateway
reset-password` is recorded by the shell that runs it. Run the binary from the
same release as the server, because opening the database applies migrations. The
desktop build keeps its data under the OS application-data directory listed in
[`docs/desktop.md`](docs/desktop.md); point `--data-dir` there to reset the
sidecar's database. Published Arch packages install the binary as
`pareto-gateway`; use that name in place of the local build path above.

#### When no administrator exists

A database can contain accounts but no administrator (for example, an older
install that created a non-admin account before setting a password). On startup
it counts as `protected`, so the setup wizard is closed. Reset one account's
password, then promote that account directly:

```bash
systemctl stop pareto-gateway   # or stop the local process
pareto-gateway reset-password --email you@example.com --data-dir /srv/pareto/data
sqlite3 /srv/pareto/data/gateway.db \
  "UPDATE users SET role = 'admin', is_active = 1 WHERE email = 'you@example.com';"
systemctl start pareto-gateway
```

Stop the gateway first so this write does not race the server's own connection.
The account then signs in with the password from the reset; forced rotation is
still set, so it chooses a new password at sign-in. Packaged Arch installs keep
the database under `/var/lib/pareto-gateway` (the unit sets
`GATEWAY_DATA_DIR`), so use that directory instead of `/srv/pareto/data`.

### Model identity registry

Providers publish the same model under different ids. The gateway joins them by
an external registry before falling back to spelling normalization (D60):

```bash
pareto-gateway sync-model-registry --data-dir /srv/pareto/data
# or one source only:
pareto-gateway sync-model-registry --source models_dev
```

`models_dev` reads `https://models.dev/api.json` (`canonical_model_id`);
`openrouter` reads `https://openrouter.ai/api/v1/models` (`hugging_face_id`,
plus the OpenRouter id itself). The OpenRouter layer is also refreshed by
**Sync prices**, so a normal price sync keeps it current. The command opens the
database, so it applies pending migrations and may run the one-time duplicate
repair on first use; otherwise it only writes the `model_registry` table and
leaves prices and routing alone. Run it after adding a provider or when one
model appears twice, then reload the Models page.
The server never fetches this registry at startup, and a malformed payload is
rejected before any delete, so the previous rows survive a bad response.
A registry join changes how **current and future** writes attach an offering to
a model; existing rows whose spellings do not normalize alike are not merged
retroactively, because the one-time repair only uses spelling identity. Check
the upstream license before redistributing the data; see
[`docs/research/03-data-sources.md`](docs/research/03-data-sources.md).

### API surfaces

| Surface | Routes | Authentication |
| --- | --- | --- |
| OpenAI-compatible | `POST /v1/chat/completions`, `GET /v1/models` | `Authorization: Bearer pk_live_…` or an admin session |
| Anthropic-compatible | `POST /v1/messages`, `POST /v1/messages/count_tokens` | `x-api-key: pk_live_…` or `Authorization: Bearer pk_live_…` |

Both surfaces share the same catalog, combos, aliases, budgets, breakers, usage
rows and request logs. The Anthropic surface is documented in
[`docs/specs/anthropic-compat.md`](docs/specs/anthropic-compat.md); it is not
part of `/openapi.json`.

### Anthropic-compatible clients

Point Claude Code at the gateway. `ANTHROPIC_AUTH_TOKEN` arrives as a Bearer
token and `ANTHROPIC_API_KEY` as `x-api-key`; either one works.

```bash
export ANTHROPIC_BASE_URL=http://127.0.0.1:8081
export ANTHROPIC_AUTH_TOKEN=pk_live_...
export ANTHROPIC_MODEL=claude-sonnet-4-5   # an alias, a model id, or combo:<name>
claude
```

The base URL is the gateway root; the client appends `/v1/messages` itself.
`anthropic-version` and `anthropic-beta` are accepted and not enforced.
Extended thinking, prompt caching (`cache_control`), documents, server tools and
batches are not supported: the first two are accepted and ignored, the rest are
rejected with a 400. `count_tokens` returns the gateway's reservation estimate,
not an exact Anthropic tokenizer.

Claude Code's gateway model discovery is opt-in
(`CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY=1`). It reads the existing
`GET /v1/models` and keeps only ids containing `claude` or `anthropic`. For an
alias, set `modelOverrides` in the client settings to declare the real context
window and capabilities; Claude Code otherwise assumes 1M tokens.

### Model aliases

An alias is an alternate public name for a catalog model or a combo. A
**global** alias is managed by an administrator and applies to everyone; a
**personal** alias belongs to one account and wins over a global alias with the
same name for that account. Both work on the API surfaces and appear in
`GET /v1/models` with `alias_of` naming the target. A personal alias may reuse
a model id or a global name; a global alias may not shadow an existing model or
combo id. Aliases carry no grants: access and budgets are evaluated on the
target. A personal alias's target must be visible to its account when it is
saved. A target that later becomes unroutable answers `404 model_not_found`
instead of silently falling back. Manage them on the console's **Aliases**
page: administrators see every alias and can create one for an account; users
see their own plus the globals read-only.

## HTTPS on a domain

When the gateway is meant to be reached at a public hostname, it can manage its
own certificate (decision D54). Point the domain's DNS at the host, open ports
80 and 443, and start with:

```bash
GATEWAY_LISTEN=0.0.0.0:8081 \
GATEWAY_PUBLIC_DOMAIN=gateway.example.com \
GATEWAY_ACME_EMAIL=you@example.com \
./target/release/gateway
```

What happens, in order:

1. The normal HTTP listener on `GATEWAY_LISTEN` starts immediately; nothing
   waits for the certificate authority.
2. A background task binds port 80, answers the ACME HTTP-01 challenge for the
   domain, and asks Let's Encrypt for a certificate. The account key and the
   certificate live in `<data>/tls/` (`account.json`, `fullchain.pem`,
   `privkey.pem`; the private files are mode `0600`).
3. Once a certificate exists, the gateway serves the same console and API over
   HTTPS on `GATEWAY_HTTPS_PORT` and answers every other port-80 request with a
   `308` to `https://<domain>/…`. HTTPS responses carry
   `Strict-Transport-Security: max-age=31536000`.
4. Renewal starts 30 days before expiry and hot-swaps the TLS configuration;
   no restart is needed and in-flight connections finish on the old one.

A certificate inside that 30-day window is installed and served before the
renewal attempt starts, so a restart or a failed renewal keeps HTTPS up until
the certificate actually expires.

The plain-HTTP listener on `GATEWAY_LISTEN` keeps serving. That is deliberate:
a reverse proxy on another port, a local operator, and the desktop app do not
lose access, and a failed renewal never takes the gateway down. With
`GATEWAY_HTTP01_ON_DEMAND=1` the port-80 listener is not kept open at all: it is
bound only while a challenge is answered, so between attempts there is no
HTTP→HTTPS redirect and nothing listens on port 80. A renewal attempt reopens it
briefly about 30 days before expiry, then closes it again. `/api/setup/status`
reports `tls: {enabled, domain, reason, error, expires_at}`; `reason` is
`local`, `no_domain`, `off`, or `pending`, and a failure fills `error` while
`enabled` stays `false`. Settings shows the same facts, and the console shows a
banner when a public bind is serving plain HTTP or a renewal is failing.

Requirements and limits:

- Ports 80 and 443 must be reachable from the internet; binding port 80 usually
  needs root or `CAP_NET_BIND_SERVICE` held for the process lifetime. Socket
  activation does not fit: the gateway binds the port itself, and with
  `GATEWAY_HTTP01_ON_DEMAND=1` again at every renewal.
- A loopback, RFC 1918, or link-local bind is never upgraded: a public CA cannot
  validate a private address. TLS stays off with reason `local`.
- The domain must resolve to this host and answer `/.well-known/acme-challenge/*`
  over port 80. A firewall or proxy that swallows port 80 makes HTTP-01 fail.
- Let's Encrypt rate-limits issuance. For a first try, or while changing DNS,
  use `GATEWAY_ACME_DIRECTORY=https://acme-staging-v02.api.letsencrypt.org/directory`;
  staging certificates are not trusted by browsers.
- Live issuance was **not** verified in this repository's test environment (no
  public domain and no ports 80/443). The decision matrix, the challenge
  endpoint, the redirect, the certificate store, renewal scheduling, and both
  issuance outcomes are covered with unit tests and a fake provider; verify the
  network path on a real host as described above.
- The desktop build stays on plain HTTP over loopback; see
  [`docs/desktop.md`](docs/desktop.md).

Frontend (development, proxying the API to `127.0.0.1:8081`):

```bash
cd web
pnpm install
pnpm start
```

## Production build

```bash
just build             # one binary: target/release/gateway
just build-api         # api-only binary (no embedded UI)
```

`just build` runs the Angular build first (pnpm), embeds it in the binary and
compresses the result with `upx`, so production is a single artifact.
`just build-api` skips both the UI and the compression. The task runner is
`just` (see `Justfile`); `just check` is the full quality gate and `just` lists
every recipe. Size (release, `lto = "thin"`, `strip`; measured 2026-12-11 at
`9c19eee`):

| Build | Command | Size |
| --- | --- | --- |
| with UI embedded, upx | `just build` | 10.39 MiB (10,896,004 B) |
| api-only, no upx | `just build-api` | 27.55 MiB (28,891,112 B) |

The console is about 0.9 MB of static assets; `upx` is what makes the shipped
single binary smaller on disk than the uncompressed api-only one. CI does not
run `upx`, so the prebuilt tarballs below carry uncompressed binaries.

Serving rules: hashed assets (`main-<hash>.js`) are served with
`Cache-Control: immutable`, `index.html` with `no-store`, and any path without a
file extension falls back to `index.html` so Angular routes survive a reload.

### Prebuilt server binaries

CI (`.github/workflows/ci.yml`, the `gateway` job) builds and uploads both
server binaries for Linux and Windows. The version in the names comes from
`[workspace.package] version` in the root `Cargo.toml`:

| Artifact | Contents |
| --- | --- |
| `pareto-gateway-<version>-linux-x86_64` (`.tar.gz`) | `pareto-gateway` (embedded UI), `pareto-gateway-api` (api-only), `LICENSE`, `README.md` |
| `pareto-gateway-<version>-windows-x64` (`.zip`) | `pareto-gateway.exe` (embedded UI), `pareto-gateway-api.exe` (api-only), `LICENSE`, `README.md` |

Download them from the workflow run's **Artifacts** section, or from the GitHub
Release when the commit is tagged `v*`. The embedded-UI binary is a single file:
run it and open `http://127.0.0.1:8081/` (see *Run* above). See
[`docs/desktop.md`](docs/desktop.md) for the desktop installers.

## Environment

| Variable | Default | Meaning |
| --- | --- | --- |
| `GATEWAY_LISTEN` | `127.0.0.1:8081` | Bind address |
| `GATEWAY_DATA_DIR` | `./data` | Database directory |
| `GATEWAY_MASTER_KEY` | generated | 32 bytes (base64url or hex) that encrypt provider credential secrets (AES-256-GCM). When absent, a key is generated on first start into `<data>/master.key` (mode `0600`) and reused; an explicit value wins. To supply one: `openssl rand -base64 32 \| tr '+/' '-_'` |
| `GATEWAY_ADMIN_EMAIL` / `GATEWAY_ADMIN_PASSWORD` | unset | Optional non-interactive shortcut: when **both** are set and no user exists, the first admin is created at startup (flagged for password rotation). Otherwise the setup wizard runs. Half a configuration fails startup. |
| `GATEWAY_ALLOW_PUBLIC_NO_AUTH` | unset | Set to `1` to start on a non-loopback bind while in `setup` or `unprotected` mode. Without it such a start is refused; with it the console keeps a red exposure banner. |
| `GATEWAY_TIMEZONE` | `UTC` | IANA timezone (e.g. `Asia/Tehran`) for budget-period boundaries and usage-rollup days. Startup fails on an unknown zone. |
| `GATEWAY_INSECURE_COOKIES` | unset | Set to `1` to send session cookies without `Secure`, so the gateway works over plain HTTP during development. Without it cookies are `Secure` whenever TLS is active. |
| `GATEWAY_TLS` | `auto` | `auto` obtains a Let's Encrypt certificate when the bind is public and `GATEWAY_PUBLIC_DOMAIN` is set; `off` keeps plain HTTP on every bind. A loopback/private bind never gets TLS, even with a domain. |
| `GATEWAY_PUBLIC_DOMAIN` | unset | Public hostname for the certificate (e.g. `gateway.example.com`). Must point at this host and be reachable on ports 80 and 443. |
| `GATEWAY_ACME_EMAIL` | unset | Contact address registered with the ACME account (Let's Encrypt expiry notices). Optional but recommended. |
| `GATEWAY_HTTPS_PORT` | `443` | Port HTTPS is served on. Port 80 stays reserved for ACME HTTP-01 challenges and the HTTP→HTTPS redirect, unless `GATEWAY_HTTP01_ON_DEMAND=1`. |
| `GATEWAY_HTTP01_ON_DEMAND` | unset | Set to `1` to bind port 80 only while an ACME HTTP-01 challenge is being answered, and release it as soon as the attempt ends. A start with a usable stored certificate never binds port 80; each renewal attempt reopens it briefly about 30 days before expiry. Between attempts there is no process on port 80 and no HTTP→HTTPS redirect. The process must keep `CAP_NET_BIND_SERVICE` for its lifetime. Without the variable, port 80 stays bound for challenges and redirects (D75). |
| `GATEWAY_ACME_DIRECTORY` | Let's Encrypt production | ACME directory URL. Use `https://acme-staging-v02.api.letsencrypt.org/directory` for a staging dry run. |
| `GATEWAY_TRUSTED_PROXY` | unset | Comma-separated IPv4/IPv6 CIDRs of reverse proxies allowed to vouch for the client address via `X-Forwarded-For`/`X-Real-IP` (e.g. `10.0.0.0/8,127.0.0.1/32`). This decides the client IP used for login rate limiting and audit rows: when unset, the peer address is the client and those headers are ignored ([review finding 4](docs/reviews/2026-11-16-m1-backend.md)). Startup warns when listening on a non-loopback address without it. |
| `GATEWAY_MAX_BODY_BYTES` | `33554432` (32 MiB) | Largest `POST /v1/chat/completions` or `POST /v1/messages` request body. The only conversation-length bound: there is no message-count limit (D62). |
| `GATEWAY_TIMEOUT_CONNECT_MS` | `10000` | Upstream TCP connect timeout |
| `GATEWAY_TIMEOUT_FIRST_BYTE_MS` | `30000` | Budget from upstream request start to the first response byte |
| `GATEWAY_TIMEOUT_IDLE_MS` | `60000` | Maximum gap between upstream body chunks |
| `GATEWAY_TIMEOUT_TOTAL_MS` | `600000` | Total budget for one client request, failover attempts included |
| `GATEWAY_TELEMETRY_REFRESH_MS` | `30000` | How often the per-offering routing telemetry (TTFT, tokens/sec, latency, failure rate) rebuilds from `usage_events` |
| `GATEWAY_BREAKER_THRESHOLD` | `5` | Consecutive failures before a (credential, offering) circuit breaker excludes the pair from routing |
| `GATEWAY_BREAKER_COOLDOWN_MS` | `60000` | How long an open circuit breaker excludes the pair before a probe |
| `RUST_LOG` | `gateway=info` | Log filter |

## Checks

```bash
just check     # Rust gate + api-only build + UI build/tests/formatting
just verify    # just check, then the production binary
```

`just` lists every recipe (`just build`, `just test`, `just dev`, `just dev-ui`,
`just ui-test`, ...).

The console in `web/` is styled with indented Sass (`.sass`, D53): the global
entry is `web/src/styles.sass` and every component has its own `.sass` file. No
`.css` file may exist under `web/src` — a Vitest guardrail fails if one appears.
Prettier cannot format the indented syntax and is not used for it; the Angular
build is the syntax check. See [`web/README.md`](web/README.md).

## Dependencies and the cargo cache

`crates.io` is reachable again (2026-11-17), so `cargo add` works normally.
Every recipe still passes `--offline` because `Cargo.lock` plus the local
cache is enough to build, which keeps the gate reproducible and network-free.
Add a dependency with one online `cargo add`, commit the updated lockfile, and
the offline gate keeps working.

## Contributing

`main` is always releasable and every change lands through a short-lived branch
and a pull request that passes CI. The workflow, branch names, commit format and
release process are in [`CONTRIBUTING.md`](CONTRIBUTING.md); the engineering
rules are in [`AGENTS.md`](AGENTS.md). Current state, open items and the reading
order for a new session are in [`docs/HANDOFF.md`](docs/HANDOFF.md).

## License

**MIT** — see [`LICENSE`](LICENSE). Third-party notices (fonts under OFL,
LMArena data under CC BY 4.0, dependency licenses) are in
[`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md).

## Status

Milestones M0–M5 are implemented, and `v0.2.0` (2026-12-11) ships the work
since `v0.1.3`: the `pareto-core`/`pareto-gateway` split, the
Anthropic-compatible `/v1/messages`, model aliases, provider-reported cost and
spend per serving credential. The per-stage table with closing commits lives in
the [`PLAN.md` status table](PLAN.md#status); the upgrade actions this tag
requires are in
[`docs/release-notes/v0.2.0.md`](docs/release-notes/v0.2.0.md).
