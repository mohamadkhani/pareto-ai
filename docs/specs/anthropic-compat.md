# Spec: Anthropic-compatible `/v1/messages` and model aliases

Status: shipped 2026-12-09 — closed by `8e066f0`. Owner: chief-of-staff (session
`anthropic-compat`). Conventions: [`AGENTS.md`](../../AGENTS.md). Decisions:
D77 (the surface), D78 (aliases). Supersedes the "no non-OpenAI wire
protocols" clause of D3; it does not supersede D3's rule that providers are
reached in one wire format — the outbound side stays OpenAI for now.

## Goal

A client that speaks the Anthropic Messages API (Claude Code, the official
Python/TypeScript SDKs) points its base URL at the gateway and works: text,
images, tools, streaming, `count_tokens`, the same catalog and combos, the same
budgets, breakers, logs and usage rows. Separately, an operator can give any
catalog model or combo a global public name, and an account can give it a
personal name (an **alias**), usable on both the OpenAI and Anthropic surfaces
and visible in `GET /v1/models`.

## Scope

1. `POST /v1/messages` — JSON and SSE.
2. `POST /v1/messages/count_tokens`.
3. `pareto-core/src/protocol/anthropic/` — inbound translation, response
   rendering, SSE translation, Anthropic error rendering. No DB, routing,
   upstream or settlement code in this module.
4. Migration `migrations-engine/1003_model_aliases.sql` plus resolution on both surfaces.
5. Alias entries in `GET /v1/models`.
6. `GET/POST/PATCH/DELETE /api/aliases` (admin plane, CSRF on mutations) and
   an `/aliases` console page.

## Wire contract

### Authentication and headers

| Header | Behaviour |
| --- | --- |
| `x-api-key` | The API key, same lookup as `Authorization: Bearer` (D39/D40 rules apply) |
| `Authorization: Bearer` | Accepted as an alternative, for clients configured with `ANTHROPIC_AUTH_TOKEN` |
| `anthropic-version` | Accepted, value not enforced (baseline `2023-06-01`) |
| `anthropic-beta` | Accepted and ignored |
| `x-session-id` | Sticky-combo hint, as on `/v1/chat/completions` |
| `x-claude-code-session-id` | Sticky-combo hint when `x-session-id` is absent (Claude Code's per-session id) |
| `request-id` | Set on every response, success or error, equal to the server request id |
| `x-request-id` | Set as well, matching the existing data plane |

Unknown top-level request fields are ignored, not rejected: the SDK adds
parameters over time (`service_tier`, `speed`, `output_config`, …) and a
gateway that rejects them breaks on an SDK upgrade. Unknown *content block*
types and server tools are rejected (see the translation table); silently
dropping those would change the meaning of the conversation.

### `/v1/messages` request

```jsonc
{
  "model": "combo:fast",          // alias, upstream_model_id, models.id, canonical_name, or combo:<name>
  "max_tokens": 1024,             // required; 400 invalid_request_error when absent
  "messages": [ ... ],
  "system": "..." | [{"type":"text","text":"..."}],
  "tools": [{"name":"get_weather","description":"...","input_schema":{...}}],
  "tool_choice": {"type":"auto"} | {"type":"any"} | {"type":"tool","name":"..."} | {"type":"none"},
  "temperature": 0.7, "top_p": 1.0, "stop_sequences": ["..."],
  "stream": false,
  "metadata": {"user_id": "..."},
  "thinking": {...}, "cache_control": {...}   // accepted and ignored
}
```

### Translation table (Anthropic → internal OpenAI-shaped request)

| Anthropic input | Internal form |
| --- | --- |
| `system` string or text blocks | One `system` message; block texts joined with `\n\n`; `cache_control` stripped |
| a message with `role: "system"` | An in-place `system` message (Claude Code sends mid-conversation system messages) |
| `text` block | Text content (string when the message is text-only, part array otherwise) |
| `image` with `source.type=base64` | `image_url` part with a `data:<media_type>;base64,...` URL |
| `image` with `source.type=url` | `image_url` part with the URL |
| assistant `tool_use` block | `tool_calls` entry: `id`, `function.name`, `function.arguments` = the input as a JSON string |
| user `tool_result` block | One `tool`-role message per result, immediately after the assistant turn, in order; text content flattened; images hoisted into the message that follows |
| `thinking`, `redacted_thinking` block | Dropped (`thinking: {"type":"adaptive"}` is a request field, also ignored) |
| `document`, `search_result`, citations, any block other than text or image inside `tool_result` | `400 invalid_request_error`, code `unsupported_content` |
| `tools[]` | `{"type":"function","function":{"name","description","parameters": input_schema}}` |
| server tools (an entry with a `type` field such as `web_search_20250305`) | `400`, code `unsupported_tool` |
| `tool_choice` `auto` / `any` / `tool` / `none` | `"auto"` / `"required"` / `{"type":"function","function":{"name"}}` / `"none"` |
| `stop_sequences` | `stop` |
| `temperature`, `top_p` | Passed through unchanged |
| `top_k` | Dropped (no OpenAI equivalent) |
| `metadata.user_id` | Sticky session hint, used only when neither `x-session-id` nor `x-claude-code-session-id` is present |
| `stream: true` | `stream: true` plus `stream_options: {"include_usage": true}`, so the final usage chunk arrives |

`max_tokens` is forwarded as-is. Body-size limit: the existing
`GATEWAY_MAX_BODY_BYTES` applies unchanged.

An `image` inside a `tool_result` carries meaning (Claude Code's `Read` returns
one for an image file, and an MCP tool may return one), and the internal tool
message is text-only, so the image is hoisted into the user message that
follows the tool results: the hoisted images come first, in result order, then
that message's own blocks. A result with no text keeps an empty tool message. A
`document` inside a `tool_result` stays rejected, because the internal shape has
no provider-neutral form for it.

### `/v1/messages` non-streaming response

```jsonc
{
  "id": "msg_<request-ulid>",
  "type": "message",
  "role": "assistant",
  "model": "<the model string the client sent>",
  "content": [
    {"type": "text", "text": "..."},
    {"type": "tool_use", "id": "call_...", "name": "...", "input": {...}}
  ],
  "stop_reason": "end_turn" | "max_tokens" | "stop_sequence" | "tool_use" | "refusal" | null,
  "stop_sequence": "..." | null,
  "usage": {"input_tokens": 0, "output_tokens": 0, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}
}
```

`stop_reason` mapping: `stop` → `end_turn`, and `stop_sequence` when the text
tails one of the requested sequences; `length` → `max_tokens`; `tool_calls` →
`tool_use`; `content_filter` → `refusal`; missing → `null`.

`input` is the parsed `arguments` object. If the upstream arguments are not a
JSON object, `input` is `{}` and a warning is logged; the raw string is never
returned in `input`. The streaming path buffers the arguments and sends no
`input_json_delta` in that case, so the client builds the same empty input.
If every upstream `tool_calls` entry is dropped (for example, an empty function
name), the `tool_calls` finish reason becomes `end_turn`; the client is never
left waiting for a tool block that is not there.

### `/v1/messages` streaming

Anthropic event sequence, one JSON object per `event:` + `data:` pair, no
`[DONE]` terminator:

1. `message_start` — the message with empty `content`, `stop_reason: null`,
   and `usage.input_tokens` set to the reservation estimate, `output_tokens: 0`,
   cache fields `0`.
2. For each content block, in order: `content_block_start`, zero or more
   `content_block_delta`, `content_block_stop`. Text streams as `text_delta`
   with the block index. Tool calls stream as one `tool_use` block each
   (`input: {}` at start) with `input_json_delta` / `partial_json`.
3. `message_delta` — `stop_reason`, `stop_sequence`, and the final `usage`
   (`input_tokens`, `output_tokens`; cache fields `0`).
4. `message_stop`.

Tool-call arguments are buffered until the upstream's `finish_reason` so the
blocks can be emitted sequentially with stable indices; parallel OpenAI tool
calls therefore arrive after the text, never interleaved. Text is flushed on
every upstream chunk and is not buffered.

A `ping` event is emitted whenever no other event has been written for 15
seconds, and once before `message_stop` if the stream has been idle that long.
Claude Code aborts a response after its streaming idle timeout, and the OpenAI
upstream's reasoning pauses can leave the translated stream silent; the
upstream's own `: keep-alive` comments are not forwarded as data. `ping` is not
a content event and does not change the sequence above.

A failure after the first byte cannot change the HTTP status: it is emitted as
`event: error` with the Anthropic envelope, followed by the end of the stream.
No `message_stop` and no `[DONE]` follow an error.

### Errors

Every error on this surface uses the Anthropic envelope:

```json
{"type": "error", "error": {"type": "invalid_request_error", "message": "..."}}
```

| Status | Anthropic error type |
| --- | --- |
| 400 | `invalid_request_error` |
| 401 | `authentication_error` |
| 402 | `permission_error` |
| 403 | `permission_error` |
| 404 | `not_found_error` |
| 413 | `request_too_large` |
| 429 | `rate_limit_error` |
| 5xx | `api_error` |

The existing uniform body (`{error: {code, message, request_id}}`) stays on the
OpenAI surface; the Anthropic surface carries the code in the message text only
when it adds information. The `request-id` header is always present.

### `/v1/messages/count_tokens`

Request: `model`, `messages`, optional `system`, `tools`, `tool_choice`.
Response: `{"input_tokens": N}`. The number is the same reservation estimate
the chat pipeline uses (message text, tool schemas, image payload size), not an
exact provider tokenizer; the README says so. It reads no usage and enforces no
budget, exactly like the pipeline's pre-flight estimate.

## Claude Code client facts

Verified 2026-12-09 against
[`code.claude.com/docs/en/llm-gateway-protocol`](https://code.claude.com/docs/en/llm-gateway-protocol):

- Inference posts to `/v1/messages?beta=true`; the query string is ignored.
- A `HEAD /api/hello` connection-warming probe may arrive and may be rejected.
- The session header is `x-claude-code-session-id`; `x-claude-code-agent-id` and
  `x-claude-code-parent-agent-id` identify subagents and are not user ids.
- For a model id it does not recognize (a gateway alias), Claude Code sends
  `thinking: {"type": "adaptive"}` and may send mid-conversation system
  messages. Both are handled by the ignore rule and the in-place system message.
- It reads the stream event by event and expects the full sequence through
  `message_delta` and `message_stop`; a body that ends after a
  `content_block_start` is treated as a dropped connection.
- It aborts after its streaming idle timeout; SSE `ping` events can be the only
  bytes during a reasoning pause, so the translator emits its own.
- Gateway model discovery is opt-in (`CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY=1`),
  calls `GET /v1/models?limit=1000`, reads `id` / `display_name` /
  `description`, and keeps only ids containing `claude` or `anthropic`. The
  existing listing already answers that shape; no Anthropic-specific models
  endpoint is added.
- For an unrecognized id it assumes a 1M context window and the current
  capabilities; the client-side `modelOverrides` setting is the supported way
  to correct both for an alias.

## Model aliases

### Schema (`1003_model_aliases.sql`, `1005_alias_owner.sql`)

The table belongs to the engine, so it lands in the engine range that every
host applies (ADR 0008); the frozen gateway range `0001`-`0032` is not
extended. `1005` adds the owner without a foreign key to `users`: an engine
table cannot reference a gateway table, so `owner_subject` is the host's opaque
subject id.

```sql
-- 1003
CREATE TABLE model_aliases (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    target     TEXT NOT NULL,
    enabled    INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0,1)),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
-- 1005
ALTER TABLE model_aliases ADD COLUMN owner_subject TEXT;
CREATE UNIQUE INDEX model_aliases_global_name
    ON model_aliases (name COLLATE NOCASE) WHERE owner_subject IS NULL;
CREATE UNIQUE INDEX model_aliases_owner_name
    ON model_aliases (owner_subject, name COLLATE NOCASE) WHERE owner_subject IS NOT NULL;
```

`owner_subject IS NULL` is a global alias managed by an administrator.

### Resolution rules

1. Before the normal lookup, on **both** `/v1/chat/completions` and
   `/v1/messages`: an enabled alias for the caller wins. A personal alias
   (`owner_subject = caller`) is checked first, then a global alias
   (`owner_subject IS NULL`); the chosen target replaces `model`, then normal
   resolution continues.
2. A disabled alias is treated as absent, so the name falls through to the
   next scope (personal → global → normal model).
3. An enabled alias whose target no longer resolves (model disabled/removed,
   combo deleted) answers `404 model_not_found` with a message naming both the
   alias and the target. It never falls through to a lower scope silently.
4. `name` is unique NOCASE per scope: one global alias per name, and one alias
   per `(owner, name)`. A personal alias may reuse a callable id, a global
   name, or another account's name; that is the point of a personal name. A
   global alias still may not shadow a callable id or another global alias
   (`409 alias_name_taken`).
5. `target` must resolve to at least one routable candidate at write time;
   otherwise `400 invalid_target`. A personal alias's target must also be
   visible to its owner through the account's grants; a grant tied only to an
   API key does not count, because the alias is account-scoped. Otherwise
   `400 invalid_target`. A global alias only needs to resolve.
6. Names beginning with `combo:` are rejected (`400 invalid_name`) in both
   scopes; that is a namespace, not a model name.
7. No new grant rows are created for an alias. Access is evaluated on the
   target's offerings, exactly as if the client had sent the target.
8. A personal alias shadows a callable id for its owner: at request time the
   alias wins, and `GET /v1/models` removes the real entry with that id for
   that caller, even when the target later becomes invisible or broken: the
   name stays owned by the alias. Other callers keep the real entry. A global
   alias whose name a later discovery turns into a callable id is hidden from
   the listing instead (the real id keeps the entry).

### `GET /v1/models`

The access-filtered listing gains one entry per enabled alias the caller can
resolve: their own aliases first, then the globals. The entry mirrors the
target's `V1Model` (limits, modalities, price, reasoning) with:

- `id` = the alias name,
- `name` = the alias name,
- `alias_of` = the current callable id of the target (absent for real models).

A personal alias wins over a global alias with the same name for that caller,
and may replace a real entry's id (see rule 8). An alias whose target the
caller cannot see is skipped. No list ever contains two entries with one id.

### API (`/api/aliases`, any session, CSRF on mutations)

```jsonc
// GET /api/aliases
{"data": [{"id": "...", "name": "claude-sonnet-4-5", "target": "combo:fast",
           "target_kind": "combo", "owner": null, "owner_email": null,
           "enabled": true, "resolves": true, "editable": true,
           "created_at": "...", "updated_at": "..."}]}
// POST /api/aliases        {"name": "...", "target": "...", "enabled": true,
//                           "owner_user_id": "<admin only: omit for global>"}
// PATCH /api/aliases/{id}  {"name": "...", "target": "...", "enabled": false}
// DELETE /api/aliases/{id}
```

An administrator sees every alias and may create, edit or delete any row,
including a global one or one for a chosen account; a user sees their own plus
the globals, creates and edits only their own, and gets `403` for a global or
another account's row. `owner` is the subject id (`null` = global);
`owner_email` is the owner's email for the administrator's table (`null` for a
global or a deleted account); `editable` is computed for the caller. The owner
does not change on `PATCH`. `target_kind` is `combo` when the target starts with
`combo:`, else `model`. `resolves` is computed at read time. Mutations write an
audit row like the other admin resources.

### Console

- Route `/aliases`, nav entry **Aliases** in the Catalog group for every
  session.
- An administrator sees every row with a scope badge (`Global` or `Personal`)
  and may create a global alias or one for a chosen account (the owner
  combobox loads the account list when focused). A user sees their own rows as
  `You` (editable) and the global rows read-only.
- Table: alias, target, kind, scope, enabled, row actions. Read-only rows show
  the enabled state as a badge and offer no edit or delete.
- A **Suggestions** section above the table lists a static, dated set of
  Anthropic model ids with display name and context window; each row shows
  `Mapped` (with the target) or a **Map** button that opens the add dialog with
  the name prefilled. A user's Map creates a personal alias; when the row is
  already mapped globally, a **Personal** action creates an override for the
  same name. An administrator's Map creates a global one unless an owner is
  chosen. A personal alias can only target a model or combo the account can
  use.
- Add/edit dialog: name, target combobox, enabled, and (administrator create
  only) an owner combobox where empty means global. Edit shows the fixed scope
  and does not change the owner.
- Reuse `web/src/app/ui/` primitives; the target picker excludes alias entries
  (`alias_of`) so an alias cannot target another alias.
- Both themes and 390px are checked; keyboard and focus behaviour follow the
  existing dialog primitives.

## Documentation

- README: add the `/v1/messages` row to the API table and a short
  "Anthropic-compatible clients" section with the Claude Code environment
  (`ANTHROPIC_BASE_URL`, `ANTHROPIC_AUTH_TOKEN` or `ANTHROPIC_API_KEY`,
  `ANTHROPIC_MODEL`), plus the aliases paragraph. Document that Claude Code's
  gateway model discovery (`CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY=1`)
  reads the existing `/v1/models` and keeps only ids containing `claude` or
  `anthropic`, and that `modelOverrides` on the client supplies the context
  window and capabilities for an alias.
- `docs/live-verification.md`: a Claude Code smoke procedure (streamed answer,
  one tool call, one aliased model).
- D77, D78 and D80 in `docs/research/05-decisions.md`.
- No change to `/openapi.json`: that document describes the OpenAI surface.
  The Anthropic surface is documented by this spec and the README.

## Non-goals

- Native Anthropic **upstream** providers (D77 keeps the outbound OpenAI wire;
  the seam is `pareto-core/src/upstream/`).
- Extended thinking, prompt caching and `cache_control` semantics.
- `document`/PDF, citations, server tools, MCP connectors, batches, Files,
  `/v1/complete`, and an Anthropic-shaped `/v1/models`.
- Exact Anthropic tokenization.

## Acceptance

- A fixture test drives a full Anthropic request through a scripted upstream
  and asserts the translated OpenAI request bytes (model, messages, tools,
  tool_choice, stop, stream_options).
- An `image` inside a `tool_result` reaches the upstream as an `image_url` part
  in the user message after the tool messages, never as a 400.
- Non-streaming response: text, tool_use with parsed input, stop reason and
  stop sequence detection, usage mapping with zeroed cache fields.
- Streaming: the exact event sequence for text-only, text+tool, and
  tool-only answers; block indices stable; a mid-stream upstream failure
  produces `event: error` and ends without `message_stop`.
- Errors: 400/401/402/403/404/429/5xx produce the Anthropic envelope and the
  `request-id` header; a missing `max_tokens` is a 400.
- Auth: `x-api-key` and `Authorization: Bearer` both authenticate; a bad key
  is `authentication_error`.
- Aliases: a global alias is created/renamed/deleted by an administrator; a
  personal alias by its owner or an administrator for that owner; NOCASE
  uniqueness per scope; a global name that shadows a callable id is 409, a
  personal one is allowed; invalid targets are 400, including a target the
  owner's account cannot see; a disabled personal alias falls through to the
  global; a broken target gives the explicit 404; a model resolvable only
  through an alias works on both surfaces.
- `/v1/models`: per caller, own aliases then globals; a personal alias wins a
  name and removes the real entry it shadows for that caller, even when that
  target later becomes invisible or broken; an alias is hidden when the caller
  cannot see its target; `alias_of` names the target.
- Console: `/aliases` is available to every session; a user sees own rows
  editable and globals read-only; an administrator sees every row with the
  owner's email and can create for an account; suggestions prefill;
  a globally mapped suggestion offers a **Personal** override to a user;
  light/dark/390px verified in the browser; component tests cover both roles,
  the suggestion scopes and the dialog.
- `just check` passes.

## Risks

| Risk | Impact | Mitigation |
| --- | --- | --- |
| SSE parse/re-encode per chunk | latency and CPU on long streams | adapter works on borrowed frames; the existing 200-stream load test is extended with an Anthropic case |
| Providers ignore `stream_options.include_usage` | `message_delta` usage is an estimate | estimate is labelled as such; usage rows keep the existing estimator fallback |
| One PR for five layers | review burden | separate commits per layer; the spec is the review map |
| A personal alias shadows a name | one name means different targets per caller | owner-scoped resolution; globals keep write-time rejection; the listing removes the real id for that caller even when the target is unavailable |
| A personal alias hides a real model id from its owner | the owner loses that id in `/v1/models` and requests | D80 records it; rename or delete the alias to restore it |
| `finish_reason` arrives before the usage chunk | `message_delta` must wait | translator holds the terminal events until the stream ends |
| A silent reasoning pause on the OpenAI upstream | Claude Code aborts on its idle timeout | translator emits `ping` after 15 s without output |
