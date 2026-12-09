-- 1003_model_aliases: operator-chosen public names for a catalog model or a
-- combo (D78). An enabled alias replaces `model` before normal resolution on
-- both `/v1/chat/completions` and `/v1/messages`; access and spend stay keyed
-- to the target, so an alias never widens access and creates no grant rows.
--
-- This is an engine table, so it lives in the engine range that every host
-- applies (ADR 0008). The frozen gateway range `0001`-`0032` is not extended.
--
-- `name` is unique case-insensitively; write-time validation rejects a name
-- that shadows a currently callable id (upstream model id, model id, canonical
-- name, `combo:<name>`, or another alias) and a target that does not resolve.

CREATE TABLE model_aliases (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    target     TEXT NOT NULL,
    enabled    INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0,1)),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX model_aliases_name_unique ON model_aliases(name COLLATE NOCASE);
CREATE INDEX model_aliases_target ON model_aliases(target);
