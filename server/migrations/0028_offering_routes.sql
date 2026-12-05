-- 0028_offering_routes: per-provider (route) offerings for OpenRouter.
--
-- Decision D71. OpenRouter fronts many upstream providers (Azure, OpenAI,
-- Together, ...) and publishes a *different price per provider* for the same
-- model through `GET /api/v1/models/{author}/{slug}/endpoints`. Until now the
-- sync stored one offering per OpenRouter model at the aggregated price and
-- never told OpenRouter which provider to use.
--
-- Each upstream provider becomes its own offering under the single managed
-- `openrouter` provider row (one credential, many offerings — the offering is
-- already "the routable unit"). Three columns are added:
--
--   * `route`        — the provider's OpenRouter slug (`tag`, e.g. "azure"),
--                       the identity that makes two providers of one model two
--                       offerings. Empty for every non-openrouter offering and
--                       for a model with no per-provider endpoints.
--   * `routing_json` — the request-body fragment the upstream call merges in,
--                       e.g. {"provider":{"order":["azure"],"allow_fallbacks":
--                       false}}. Stored here so the request path stays generic
--                       and never hard-codes OpenRouter semantics.
--   * `route_removed_at` — sync-owned stale marker: non-NULL means OpenRouter
--                       no longer lists the route, so it is excluded from
--                       routing and restored (cleared) when the route returns.
--                       Kept separate from `enabled` so a sync prune never
--                       touches an operator's own disable.
--
-- The old `UNIQUE (provider_id, upstream_model_id)` cannot express this and
-- SQLite cannot drop a table-level constraint, so the table is rebuilt with
-- `UNIQUE (provider_id, upstream_model_id, route)`. `NULL` is distinct in a
-- SQLite unique index, so `route` is `TEXT NOT NULL DEFAULT ''` instead.
--
-- The rebuild fills a brand-new table and then renames *it* into place; the
-- old table is dropped first. The child tables that reference `offerings`
-- (prices, usage_events, combo_sticky_choices, ...) keep their
-- `REFERENCES offerings` clauses untouched, because the renamed table is the
-- new one (child clauses never mention its temporary name). `DROP TABLE`
-- runs an implicit DELETE, so dropping a referenced table with foreign keys
-- ON would cascade the child rows away. Migrations therefore run with foreign
-- keys off (see `db::open`); `PRAGMA foreign_keys` cannot be toggled inside
-- the transaction the migrator always opens, so the pragma is not set here.
--
-- Duplicate collapse. Every copied row gets `route = ''`, so the new key
-- `(provider_id, upstream_model_id, route)` collapses any two source rows that
-- share `(provider_id, upstream_model_id)` — and a database that somehow holds
-- such a pair (a manual restore, an out-of-band edit, a pre-release build; the
-- released schema has always carried `UNIQUE (provider_id, upstream_model_id)`)
-- would abort the copy with a UNIQUE violation and wedge the gateway at this
-- migration on every boot. The rebuild therefore keeps the oldest offering
-- (by `created_at, id`) per `(provider_id, upstream_model_id)` and repoints the
-- dropped rows' children at the keeper first. The repoint is `UPDATE OR IGNORE`
-- so a child that would collide with the keeper's own row (a one-row-per-
-- offering child such as `prices`, `telemetry_snapshots`, or a per-source
-- `offering_capabilities` claim) is left for the orphan sweep below instead of
-- aborting the migration — the keeper's row wins. A combo whose `members_json`
-- named a dropped offering keeps a dangling id, which routing already ignores
-- (an id with no offering row never matches a candidate).

CREATE TABLE offerings_new (
    id                  TEXT PRIMARY KEY,
    provider_id         TEXT NOT NULL REFERENCES providers (id) ON DELETE CASCADE,
    model_id            TEXT NOT NULL REFERENCES models (id) ON DELETE CASCADE,
    upstream_model_id   TEXT NOT NULL,
    -- OpenRouter (or another router) upstream provider slug; '' = no route.
    route               TEXT NOT NULL DEFAULT '',
    -- Body fragment merged into the upstream request (routing, not secrets).
    routing_json        TEXT,
    -- Sync-owned. Non-NULL means OpenRouter no longer lists this route for the
    -- model: the offering is excluded from routing until a later sync lists the
    -- route again, which clears the marker (the route is restored). An operator
    -- never sets this; it exists so pruning leaves `enabled` untouched and an
    -- operator's own `enabled = 0` choice is never re-enabled by the sync.
    route_removed_at    TEXT,
    context_override    INTEGER,
    max_output_override INTEGER,
    enabled             INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    -- Sealed header envelope (D17, see 0003): {"names", "values"}.
    headers_json        TEXT,
    created_at          TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at          TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (provider_id, upstream_model_id, route)
);

-- Map every duplicate offering to the keeper (oldest) of its
-- (provider_id, upstream_model_id) group. Keeper ids are never themselves
-- duplicates, so the two sets are disjoint.
CREATE TEMP TABLE offerings_dedupe AS
    SELECT id AS duplicate_id,
           FIRST_VALUE(id) OVER (
               PARTITION BY provider_id, upstream_model_id
               ORDER BY created_at, id
           ) AS keeper_id
    FROM offerings;

DELETE FROM offerings_dedupe WHERE duplicate_id = keeper_id;

-- Repoint every child at the keeper. `UPDATE OR IGNORE` skips a child that
-- would collide with the keeper's own row — the keeper wins — instead of
-- aborting the migration; the orphan sweep below then removes any child left
-- pointing at a dropped duplicate. This is uniform across the plain references
-- and the one-row-per-offering children (`prices`, `telemetry_snapshots`) and
-- the per-source `offering_capabilities` key, and it holds for any number of
-- duplicates collapsing onto one keeper.
UPDATE OR IGNORE prices
   SET offering_id = (SELECT d.keeper_id FROM offerings_dedupe d
                       WHERE d.duplicate_id = prices.offering_id)
 WHERE offering_id IN (SELECT duplicate_id FROM offerings_dedupe);

UPDATE OR IGNORE telemetry_snapshots
   SET offering_id = (SELECT d.keeper_id FROM offerings_dedupe d
                       WHERE d.duplicate_id = telemetry_snapshots.offering_id)
 WHERE offering_id IN (SELECT duplicate_id FROM offerings_dedupe);

UPDATE OR IGNORE offering_capabilities
   SET offering_id = (SELECT d.keeper_id FROM offerings_dedupe d
                       WHERE d.duplicate_id = offering_capabilities.offering_id)
 WHERE offering_id IN (SELECT duplicate_id FROM offerings_dedupe);

UPDATE OR IGNORE usage_events
   SET offering_id = (SELECT d.keeper_id FROM offerings_dedupe d
                       WHERE d.duplicate_id = usage_events.offering_id)
 WHERE offering_id IN (SELECT duplicate_id FROM offerings_dedupe);

UPDATE OR IGNORE telemetry_attempts
   SET offering_id = (SELECT d.keeper_id FROM offerings_dedupe d
                       WHERE d.duplicate_id = telemetry_attempts.offering_id)
 WHERE offering_id IN (SELECT duplicate_id FROM offerings_dedupe);

UPDATE OR IGNORE breaker_trips
   SET offering_id = (SELECT d.keeper_id FROM offerings_dedupe d
                       WHERE d.duplicate_id = breaker_trips.offering_id)
 WHERE offering_id IN (SELECT duplicate_id FROM offerings_dedupe);

UPDATE OR IGNORE combo_sticky_choices
   SET offering_id = (SELECT d.keeper_id FROM offerings_dedupe d
                       WHERE d.duplicate_id = combo_sticky_choices.offering_id)
 WHERE offering_id IN (SELECT duplicate_id FROM offerings_dedupe);

-- Orphan sweep: a child that lost a keeper-wins collision still points at a
-- dropped duplicate; remove it so no child references a non-existent offering.
DELETE FROM prices
 WHERE offering_id IN (SELECT duplicate_id FROM offerings_dedupe);

DELETE FROM telemetry_snapshots
 WHERE offering_id IN (SELECT duplicate_id FROM offerings_dedupe);

DELETE FROM offering_capabilities
 WHERE offering_id IN (SELECT duplicate_id FROM offerings_dedupe);

-- Copy only the keepers into the rebuilt table.
INSERT INTO offerings_new
    (id, provider_id, model_id, upstream_model_id, route, routing_json,
     route_removed_at, context_override, max_output_override, enabled,
     headers_json, created_at, updated_at)
SELECT
    id, provider_id, model_id, upstream_model_id, '', NULL, NULL,
    context_override, max_output_override, enabled, headers_json,
    created_at, updated_at
FROM offerings
 WHERE id NOT IN (SELECT duplicate_id FROM offerings_dedupe);

DROP TABLE offerings;

ALTER TABLE offerings_new RENAME TO offerings;

DROP TABLE offerings_dedupe;

CREATE INDEX IF NOT EXISTS idx_offerings_model_id ON offerings (model_id);
CREATE INDEX IF NOT EXISTS idx_offerings_provider_id ON offerings (provider_id);

PRAGMA foreign_key_check;