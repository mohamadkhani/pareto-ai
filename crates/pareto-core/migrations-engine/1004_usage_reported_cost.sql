-- 1004_usage_reported_cost: keep the provider's own per-request cost next to
-- the cost we compute from the offering's price row (D79; ADR 0008: the
-- engine range owns schema changes after the split, so `1001` stays frozen).
--
-- OpenRouter returns it as `usage.cost` (USD credits); every other provider
-- leaves it NULL. This is observational only: `cost_usd` stays the number
-- budgets, token caps and reports use, and `priced` is unchanged. Unknown
-- stays NULL in the ledger. In `usage_daily` a missing value is never added as
-- 0: the sum only covers rows that reported a cost, and
-- `reported_cost_requests` is its denominator.
ALTER TABLE usage_events ADD COLUMN reported_cost_usd REAL;

ALTER TABLE usage_daily ADD COLUMN reported_cost_usd REAL NOT NULL DEFAULT 0;
ALTER TABLE usage_daily ADD COLUMN reported_cost_requests INTEGER NOT NULL DEFAULT 0;
