-- 0033_access_triad: the access matrix gains wildcard and pair rows (D9
-- revision).
--
-- Two axes feed the verdict: `model` and `credential`. A row with
-- `resource_id = '*'` is that axis's default ("all models" / "all
-- credentials") and covers items added later. A `pair` row stores one
-- (model, credential) cell as `<model_id>\x1f<credential_id>` and grants that
-- cell even when neither axis allows it on its own.
--
-- Existing grants are intentionally not carried over: the operator redefines
-- access on the new screen, so this rebuild starts empty. `offering` rows stay
-- accepted for the backend path that still exposes them.
DROP TABLE IF EXISTS grants;

CREATE TABLE grants (
    id            TEXT PRIMARY KEY,
    subject_type  TEXT NOT NULL CHECK (subject_type IN ('user', 'api_key')),
    subject_id    TEXT NOT NULL,
    resource_type TEXT NOT NULL
                  CHECK (resource_type IN ('model', 'offering', 'credential', 'pair')),
    resource_id   TEXT NOT NULL,
    mode          TEXT NOT NULL CHECK (mode IN ('allow', 'deny')),
    created_by    TEXT REFERENCES users (id) ON DELETE SET NULL,
    created_at    TEXT NOT NULL,
    UNIQUE (subject_type, subject_id, resource_type, resource_id)
);

CREATE INDEX IF NOT EXISTS idx_grants_subject ON grants (subject_type, subject_id);
