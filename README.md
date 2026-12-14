# pareto-ai

A self-hosted gateway in front of several model providers. It keeps one catalog
of what those providers charge and how good their models are, and it answers a
request by choosing a model with rules you wrote.

Add a provider with its key and the gateway discovers its models and stores their
prices. Your clients keep their own SDKs and point at the gateway instead of at a
provider: it speaks `/v1/chat/completions` and `/v1/messages`. A console inside
the same binary shows the catalog, the routing decisions and what every request
cost.

## Screenshots

The console after a few days of demo traffic. The dashboard reports spend,
requests and recent activity; the Models page puts the blended price, benchmark
quality and context of every model in one sortable table.

![Dashboard: spend, requests and recent activity](docs/screenshots/dashboard.png)

![Models: blended price, benchmark quality and context in one table](docs/screenshots/models.png)

## What it does

- **One price to compare.** Every model gets a single blended per-million price
  for the token mix you actually use: input, output, cache and reasoning folded
  into one number. The separate rates stay one click away when you need them.
- **Benchmark scores beside the price.** Benchmark sources are synced on a
  schedule and attached to the models they match, so the model list sorts and
  filters on quality and price in the same place.
- **A router you can explain.** A combo keeps only the models that pass your
  rules — blended-price ceiling, minimum quality, context window, reasoning
  support — ranks what is left by your weights, and records why every other
  candidate lost.
- **Spending that stops.** User and API-key budgets and token caps are held
  before the request and booked after it, so one runaway client cannot spend a
  month's budget in an afternoon.
- **HTTPS without a second service.** No compose file, no reverse proxy, no
  certbot: the one process serves the console and the API, and with a public
  domain it obtains and renews its own certificate.
- **Any provider, added as configuration.** A provider is a base URL, a key and,
  when its API differs, a small JSON mapping that says where prices, balance and
  health live. Any upstream that speaks the OpenAI wire protocol joins the
  catalog without a new release.
- **Linux and Windows, server or desktop.** The same gateway ships as a desktop
  app with a tray icon for the machine you also work on.
- **Small.** Rust and SQLite: a 10.4 MiB binary, about 27 MiB of memory when
  idle, and no JVM, container or Redis next to it.
- **Clients unchanged.** The gateway serves the OpenAI and Anthropic API shapes
  over one catalog, one set of budgets and one log; an SDK, a script or Claude
  Code switches by changing a base URL and a key.
- **Every member has their own view.** Accounts sign in to the same console and
  see their own usage, budget and keys, and can define personal aliases for their
  own clients — a Claude-style name included — without an administrator.
- **Working after one command.** The first start opens a setup wizard and a
  usable console. Nothing else has to be assembled first, which is what lets one
  person run the gateway for a whole team.

## Install

Every [release](https://github.com/mohamadkhani/pareto-ai/releases) carries the
server binaries and the desktop installers.

| Platform | Take | Then |
| --- | --- | --- |
| Linux x86_64 | `pareto-ai-<version>-linux-x86_64.tar.gz` | `tar xzf … && cd pareto-ai-<version>-linux-x86_64 && ./pareto-gateway` |
| Windows x64 | `pareto-ai-<version>-windows-x64.zip` | run `pareto-gateway.exe` |
| Arch Linux | `pareto-ai-bin` from the AUR | `yay -S pareto-ai-bin`, then `systemctl enable --now pareto-gateway` |
| Desktop (Linux, Windows) | `.deb`, `.rpm`, `.AppImage`, `.msi`, `.exe` | [docs/desktop.md](docs/desktop.md) |

The Linux tarball also carries the api-only binary (same routes, no console), a
systemd unit, its configuration file and the sysusers definition.

## First run

```bash
./pareto-gateway        # console on http://127.0.0.1:8081, data in ./data
```

The first visit opens a setup wizard: create the administrator, or choose to run
without a password on this machine. Then, in the console:

1. **Providers → New provider** takes a preset, or a base URL and a credential.
   **Load models** imports the catalog and prefills the price mapping from the
   provider's connector.
2. **Models** shows what was imported — price, blended price, quality, context —
   and lets you enable what the team may use.
3. **Users** creates accounts; the user drawer holds keys, budgets, token caps
   and grants. Each account then signs in to the same console and sees its own
   usage and keys.
4. **Combos** puts a group of models behind one name with the routing rules
   described above.

Send the first request:

```bash
curl http://127.0.0.1:8081/v1/chat/completions \
  -H 'authorization: Bearer pk_live_…' \
  -H 'content-type: application/json' \
  -d '{"model":"<id from GET /v1/models>",
       "messages":[{"role":"user","content":"hello"}]}'
```

## Connect your clients

| Surface | Routes | Authentication |
| --- | --- | --- |
| OpenAI-compatible | `POST /v1/chat/completions`, `GET /v1/models` | `Authorization: Bearer pk_live_…` or an admin session |
| Anthropic-compatible | `POST /v1/messages`, `POST /v1/messages/count_tokens` | `x-api-key: pk_live_…` or `Authorization: Bearer pk_live_…` |

Both surfaces share the same catalog, combos, aliases, budgets, breakers, usage
rows and request logs. Point an OpenAI SDK at `http://127.0.0.1:8081/v1`.

### Claude Code

Claude Code speaks the Anthropic Messages API, so it connects to the gateway
directly — no proxy and no Anthropic key on the machine. `ANTHROPIC_AUTH_TOKEN`
arrives as a Bearer token and `ANTHROPIC_API_KEY` as `x-api-key`; either works.

```bash
export ANTHROPIC_BASE_URL=http://127.0.0.1:8081
export ANTHROPIC_AUTH_TOKEN=pk_live_...
export ANTHROPIC_MODEL=claude-fast   # an alias, a model id, or combo:<name>
claude
```

The base URL is the gateway root; the client appends `/v1/messages` itself. An
alias gives any model or combo a Claude-shaped name, which is how Claude Code
keeps working with providers that never published one:

1. On the console's **Aliases** page, create an alias — for example `claude-fast`
   pointing at a combo, or at one catalog model. A global alias needs an
   administrator and must not shadow an existing model or combo id; a personal
   alias is yours to create, applies only to you, and may reuse a callable id.
2. Set `ANTHROPIC_MODEL` to that alias. The alias resolves to whatever it points
   at, so the model behind it can change without touching the client, and the
   request is still routed, budgeted and logged like any other.
3. To see the aliases in Claude Code's picker, enable gateway discovery with
   `CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY=1`. It reads `GET /v1/models` and
   keeps ids containing `claude` or `anthropic`, so Claude-named aliases appear
   there; set `modelOverrides` in the client settings to declare an alias's real
   context window and capabilities, since Claude Code otherwise assumes 1M
   tokens.

`anthropic-version` and `anthropic-beta` are accepted and not enforced. Extended
thinking, prompt caching (`cache_control`), documents, server tools and batches
are not supported: the first two are accepted and ignored, the rest are rejected
with a 400. `count_tokens` returns the gateway's reservation estimate, not an
exact Anthropic tokenizer.

### Behind a reverse proxy

When another web server owns ports 80 and 443, it terminates TLS and the
gateway never binds port 80. `pareto-acme` (a second binary in the same crate)
obtains the certificate with the same ACME implementation and writes
`<data>/tls/fullchain.pem` and `privkey.pem`; the web server serves the
challenge and loads the files.

```bash
GATEWAY_PUBLIC_DOMAIN=app.example.com \
GATEWAY_HTTP01_WEBROOT=/var/www/acme \
GATEWAY_DATA_DIR=/var/lib/app \
GATEWAY_ACME_EMAIL=you@example.com \
pareto-acme
```

The web server must map `/.well-known/acme-challenge/` to
`/var/www/acme/.well-known/acme-challenge/`, serve the file bytes unchanged,
and reload after `<data>/tls/fullchain.pem` changes. Run `pareto-acme` from a
daily timer: it prints the stored expiry and makes no network call until the
certificate is inside the 30-day renewal margin, then renews it. It binds no
port and never starts or restarts the gateway (decision D81).

### Model aliases

An alias is an alternate public name for a catalog model or a combo. A **global**
alias is managed by an administrator and applies to everyone; a **personal**
alias belongs to one account and wins over a global alias with the same name for
that account. Both work on the API surfaces and appear in `GET /v1/models` with
`alias_of` naming the target. A personal alias may reuse a model id or a global
name; a global alias may not shadow an existing model or combo id. Aliases carry
no grants: access and budgets are evaluated on the target. A personal alias's
target must be visible to its account when it is saved. A target that later
becomes unroutable answers `404 model_not_found` instead of silently falling
back. Manage them on the console's **Aliases** page: administrators see every
alias and can create one for an account; an account creates and edits its own
personal aliases and sees the global ones read-only.

## HTTPS on a domain

When the gateway is meant to be reached at a public hostname, it can manage its
own certificate (decision D54). Point the domain's DNS at the host, open ports
80 and 443, and start with:

```bash
GATEWAY_LISTEN=0.0.0.0:8081 \
GATEWAY_PUBLIC_DOMAIN=gateway.example.com \
GATEWAY_ACME_EMAIL=you@example.com \
./pareto-gateway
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

## Configuration

Every default below is what a bare `./pareto-gateway` picks; nothing has to be
set to start on the machine you are sitting at.

| What | Where it comes from |
| --- | --- |
| Listen address | `127.0.0.1:8081` (`GATEWAY_LISTEN` overrides) |
| Data | `./data/gateway.db`, created with migrations (`GATEWAY_DATA_DIR` overrides) |
| Credential master key | `GATEWAY_MASTER_KEY` when set; otherwise generated on first start into `./data/master.key` (mode `0600`) and reused. Only the path is logged. |
| First account | The setup wizard when no user exists (`GATEWAY_ADMIN_EMAIL` + `GATEWAY_ADMIN_PASSWORD` still create it non-interactively at startup) |
| TLS | Off on the loopback default. A public bind with `GATEWAY_PUBLIC_DOMAIN` obtains a certificate automatically (*HTTPS on a domain* above) |

### Environment variables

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
| `GATEWAY_HTTP01_WEBROOT` | unset | Read by `pareto-acme`, not the server: absolute document root where the HTTP-01 token is written instead of binding port 80. The reverse proxy must serve `/.well-known/acme-challenge/` from it (D81). |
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

### Authentication modes

| Mode | Meaning | How it ends |
| --- | --- | --- |
| `setup` | No account exists; only the wizard and login routes answer. | Create the first admin. |
| `unprotected` | Setup was explicitly skipped. `/api/*` and `/v1/*` act as a trusted local operator; sessions stay off. Account creation is blocked in this mode. | Set a password (wizard or Settings) — creates the first admin. |
| `protected` | At least one account exists; session auth and CSRF apply as usual. | — |

Exposure rule: binding a **non-loopback** address while in `setup` or
`unprotected` refuses to start, because every route would be reachable without a
password. Set `GATEWAY_ALLOW_PUBLIC_NO_AUTH=1` to start anyway (not
recommended); the console then shows a red banner until a password is set.
Loopback peers and desktop-wrapper origins (`tauri://localhost`,
`https://tauri.localhost`, `wails://...`) count as local for the wizard and the
banner. With the override, setup still has to be finished **locally** (or with
the `GATEWAY_ADMIN_*` shortcut): the wizard's writes are loopback-only, and a
cross-site `Origin` is refused so a random web page cannot claim the first
account.

## Reset a forgotten password

Password resets are an admin action (D2), so there is no email flow. If the last
admin has forgotten the password, reset it on the host that holds the database:

```bash
./pareto-gateway reset-password --email admin@example.com
# when the database has exactly one real account, the email can be omitted
# (the local-operator placeholder does not count):
./pareto-gateway reset-password --data-dir /srv/pareto/data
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

### When no administrator exists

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

## Catalog maintenance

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

## Docs

| Document | For |
| --- | --- |
| [`docs/development.md`](docs/development.md) | building from source, `just` recipes, the quality gate, CI artifacts |
| [`docs/desktop.md`](docs/desktop.md) | desktop installers, packaging, signing, AUR |
| [`docs/live-verification.md`](docs/live-verification.md) | the networked check against a real provider |
| [`PLAN.md`](PLAN.md) | milestones and their status |
| [`docs/research/`](docs/research/README.md) | dated research notes and the numbered decisions (D1…) |
| [`docs/release-notes/`](docs/release-notes) | per-release upgrade notes |
| [`CONTRIBUTING.md`](CONTRIBUTING.md) | branch, PR, commit and release workflow |
| [`docs/HANDOFF.md`](docs/HANDOFF.md) | current state and open items |

## License

**MIT** — see [`LICENSE`](LICENSE). Third-party notices (fonts under OFL,
LMArena data under CC BY 4.0, dependency licenses) are in
[`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md).

## Status

`v0.2.0` (2026-12-11) is the current release. The milestone table with closing
commits is in the [`PLAN.md` status table](PLAN.md#status); the upgrade actions
for this release are in
[`docs/release-notes/v0.2.0.md`](docs/release-notes/v0.2.0.md).
