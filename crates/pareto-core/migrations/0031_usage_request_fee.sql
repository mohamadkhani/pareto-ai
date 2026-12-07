-- 0031_usage_request_fee: expose the provider's flat per-request fee in the
-- raw usage ledger. Like the per-token prices, this is provider cost, never a
-- sale price or a customer credit amount. Unknown stays NULL; a known zero
-- stays 0.0, matching the existing price-row semantics.
ALTER TABLE usage_events ADD COLUMN request_fee_usd REAL;
