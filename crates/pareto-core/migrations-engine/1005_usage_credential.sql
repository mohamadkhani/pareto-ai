-- 1005_usage_credential: attribute usage to the serving credential (D76).
--
-- `usage_daily` could group spend by day, user, and offering, but the
-- credential that actually served a request lived only on `request_logs`.
-- The admin report needs a credential grouping, so the credential id is
-- written to the ledger at settlement and folded into the rollup:
--
-- * `usage_events.credential_id` is the same value settlement already puts on
--   `request_logs` (the final attempt's credential). It is nullable and
--   references the credential; rows written before this migration, and
--   pre-send refusals that never picked a credential, stay NULL.
-- * `usage_daily` gains a `credential_id` key column. Like `user_id` and
--   `offering_id`, a missing credential is stored as `''` so deleted
--   credentials keep their spend visible instead of dropping it from totals.
--   There is deliberately no foreign key: `ON DELETE SET NULL` cannot coexist
--   with the `''` sentinel, and the rollup must survive a credential delete.
--
-- The table is rebuilt because SQLite cannot add a primary-key column in
-- place. Existing rows are copied with `credential_id = ''`; the next rollup
-- rebuild re-derives them from `usage_events`, which also predates the column
-- and therefore stays `''` for historical usage. `1004` already added the
-- provider-reported cost columns, so the rebuilt table carries them over
-- unchanged.

ALTER TABLE usage_events ADD COLUMN credential_id TEXT REFERENCES provider_credentials (id) ON DELETE SET NULL;

CREATE TABLE usage_daily_new (
    day                      TEXT NOT NULL,
    user_id                  TEXT NOT NULL,
    offering_id              TEXT NOT NULL,
    credential_id            TEXT NOT NULL DEFAULT '',
    input_tokens             INTEGER NOT NULL DEFAULT 0,
    output_tokens            INTEGER NOT NULL DEFAULT 0,
    requests                 INTEGER NOT NULL DEFAULT 0,
    cost_usd                 REAL NOT NULL DEFAULT 0,
    unpriced_requests        INTEGER NOT NULL DEFAULT 0,
    priced_requests          INTEGER NOT NULL DEFAULT 0,
    partial_requests         INTEGER NOT NULL DEFAULT 0,
    refused_requests         INTEGER NOT NULL DEFAULT 0,
    reported_cost_usd        REAL NOT NULL DEFAULT 0,
    reported_cost_requests   INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, user_id, offering_id, credential_id)
);

INSERT INTO usage_daily_new
    (day, user_id, offering_id, credential_id, input_tokens, output_tokens, requests,
     cost_usd, unpriced_requests, priced_requests, partial_requests, refused_requests,
     reported_cost_usd, reported_cost_requests)
SELECT
    day, user_id, offering_id, '', input_tokens, output_tokens, requests,
    cost_usd, unpriced_requests, priced_requests, partial_requests, refused_requests,
    reported_cost_usd, reported_cost_requests
FROM usage_daily;

DROP TABLE usage_daily;

ALTER TABLE usage_daily_new RENAME TO usage_daily;

-- The credential report groups spend by credential, optionally narrowed to a
-- day range; an unbounded report scans this index instead of the table.
CREATE INDEX IF NOT EXISTS idx_usage_daily_credential
    ON usage_daily (credential_id, day);
