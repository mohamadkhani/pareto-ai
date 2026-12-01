-- 0023_offering_capabilities: capability facts belong to the offering (D67).
--
-- `models.capabilities_json` was written by the OpenRouter sync and then read
-- as if it described every offering of that model. It does not: a model
-- reached through OpenRouter and the same model reached through a generic
-- provider are different things to call, with different accepted parameters.
-- A provider may publish `"supported_parameters": []` for a model that its
-- own endpoint does accept `reasoning_effort` for (verified by calling it),
-- and reading the model-level column then described the wrong deployment.
--
-- Capability is therefore stored per offering, as an append-only set of
-- claims, each tagged with where it came from:
--
--   * `declared` — the provider itself said so, in its `GET /models`
--     document (`supported_parameters`). Rewritten by discovery/sync.
--   * `manual`   — an operator stated it for this offering. Outlives
--     discovery, which never touches it.
--   * `observed` — the gateway saw it work: a request carried an
--     `reasoning_effort` and the response came back with reasoning content.
--     Only ever adds evidence, never removes it.
--
-- One row per `(offering_id, source)`, so a claim is never overwritten by a
-- different claim's source. Reading applies `observed > manual > declared`
-- and stays silent when no source states anything: unknown is not "no".
--
-- `models.capabilities_json` stays: its `display_name` is the label the
-- model list shows. It is no longer a source for reasoning decisions.
--
-- Timestamps are UTC ISO-8601 with milliseconds and a trailing Z.

CREATE TABLE IF NOT EXISTS offering_capabilities (
    offering_id     TEXT NOT NULL REFERENCES offerings (id) ON DELETE CASCADE,
    -- Where this claim came from (see header).
    source          TEXT NOT NULL
                    CHECK (source IN ('declared', 'manual', 'observed')),
    -- 1 = the offering can produce reasoning, 0 = an operator said it cannot.
    reasoning       INTEGER CHECK (reasoning IN (0, 1)),
    -- JSON array of effort labels this offering accepts, e.g. ["low","high"].
    efforts_json    TEXT,
    -- The label used when a request names none, when known.
    default_effort  TEXT,
    updated_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (offering_id, source)
);

-- Offerings are looked up by id on every listing and every routed request;
-- the primary key covers that. Discovery rewrites `declared` in bulk, so an
-- index on the source keeps that write cheap as the catalog grows.
CREATE INDEX IF NOT EXISTS offering_capabilities_source
    ON offering_capabilities (source);

-- Backfill: today's model-level claim was produced by the OpenRouter sync, so
-- it describes the OpenRouter offerings only. Copy it onto those offerings so
-- a working setup keeps advertising what it advertised before, and leave
-- every other provider's offerings with no claim at all (the honest state:
-- their provider never said anything).
INSERT OR IGNORE INTO offering_capabilities
    (offering_id, source, reasoning, efforts_json, default_effort, updated_at)
SELECT
    o.id,
    'declared',
    CASE
        WHEN m.capabilities_json IS NULL THEN NULL
        WHEN m.capabilities_json LIKE '%"include_reasoning"%'
          OR m.capabilities_json LIKE '%"reasoning"%'
        THEN 1
        WHEN m.capabilities_json LIKE '%"reasoning_effort"%'
          OR m.capabilities_json LIKE '%"reasoning.max_tokens"%'
          OR m.capabilities_json LIKE '%"verbosity"%'
        THEN 1
        ELSE NULL
    END,
    NULL,
    NULL,
    strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
FROM offerings o
JOIN models m ON m.id = o.model_id
JOIN providers pr ON pr.id = o.provider_id
WHERE pr.preset = 'openrouter'
  AND m.capabilities_json IS NOT NULL;