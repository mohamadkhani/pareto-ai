-- 0031_provider_events: durable provider events for commercial consumers.
--
-- The engine writes one row per price change or balance crossing in the same
-- transaction as the change itself (transactional outbox), so a crash between
-- the change and a consumer read cannot lose the event. `payload_json` is the
-- versioned document (`events::SCHEMA_VERSION`); the columns are the query
-- surface for the console's admin bot, which consumes `delivered_at IS NULL`
-- rows and then marks them delivered.
--
-- This table carries provider costs and balances only. No sale price, credits,
-- payment data, Telegram token, or console-specific formatting belongs here.
--
-- `balance_low_alerted` makes the threshold crossing durable: 1 means the
-- current below-threshold stretch already produced a `provider.balance_low`.
-- It is reset when a usable balance is at or above the threshold (or no
-- threshold is set), so the next crossing alerts again.

CREATE TABLE provider_events (
    id             TEXT PRIMARY KEY,
    schema_version INTEGER NOT NULL,
    kind           TEXT NOT NULL CHECK (kind IN (
        'provider.price_changed',
        'provider.balance_low',
        'provider.balance_fetch_failed'
    )),
    provider_id    TEXT NOT NULL REFERENCES providers (id) ON DELETE CASCADE,
    credential_id  TEXT REFERENCES provider_credentials (id) ON DELETE SET NULL,
    offering_id    TEXT REFERENCES offerings (id) ON DELETE SET NULL,
    model_id       TEXT REFERENCES models (id) ON DELETE SET NULL,
    source         TEXT NOT NULL,
    occurred_at    TEXT NOT NULL,
    effective_at   TEXT NOT NULL,
    payload_json   TEXT NOT NULL,
    delivered_at   TEXT,
    created_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE INDEX idx_provider_events_pending
    ON provider_events (occurred_at) WHERE delivered_at IS NULL;
CREATE INDEX idx_provider_events_provider
    ON provider_events (provider_id, occurred_at DESC);

ALTER TABLE provider_credentials ADD COLUMN balance_low_alerted INTEGER NOT NULL DEFAULT 0
    CHECK (balance_low_alerted IN (0, 1));
