-- Last "test this offering" result per (offering, credential).
--
-- The probe is a real, tiny chat completion sent straight upstream with one
-- chosen credential (no routing, no grants, no breaker or telemetry
-- side-effects). Only the last outcome is kept: the operator needs the current
-- state, not a history, and the generated answer is never stored.
CREATE TABLE IF NOT EXISTS offering_tests (
    offering_id   TEXT NOT NULL REFERENCES offerings (id) ON DELETE CASCADE,
    credential_id TEXT NOT NULL REFERENCES provider_credentials (id) ON DELETE CASCADE,
    status        TEXT NOT NULL CHECK (status IN ('ok', 'error')),
    http_status   INTEGER,
    latency_ms    INTEGER NOT NULL,
    error         TEXT,
    tested_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (offering_id, credential_id)
);

CREATE INDEX IF NOT EXISTS offering_tests_credential
    ON offering_tests (credential_id);
