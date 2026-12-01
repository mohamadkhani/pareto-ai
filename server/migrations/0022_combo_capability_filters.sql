-- 0022_combo_capability_filters: capability filters on a combo (D66).
--
-- `min_quality` and `max_mix_price_per_m` (D65) let an operator cut the catalog
-- by what a request costs. Operators also need to cut it by what a model can
-- *do*, so an agent-only combo never routes to a model that cannot reason:
--
--   * `require_reasoning` — when 1, only models that can produce reasoning
--     survive (the model's `capabilities_json` names `reasoning` or
--     `include_reasoning`, or states an explicit reasoning object). NULL means
--     the filter is off, which is the behaviour of every existing combo.
--   * `required_efforts_json` — a JSON array of effort labels the model must
--     all accept, e.g. `["high"]`. A model whose capabilities do not state
--     its labels does not qualify: unknown is never taken for yes. NULL means
--     the filter is off.
--   * `min_context_length` — the smallest effective context window (the
--     offering override wins, like `/v1/models`) a member must have. A combo
--     with this set guarantees that a request up to that window always finds
--     at least one member. NULL means the filter is off.
--   * `default_effort` — the `reasoning_effort` the gateway adds to a request
--     that names none, so the filter above actually applies to what is sent
--     upstream. NULL leaves the request untouched (the behaviour today).
--
-- Every column is nullable with a NULL default, so existing combos keep their
-- exact behaviour: a filter nobody set is a filter that excludes nobody.
-- Forward-only (one new migration, no edits to applied ones).

ALTER TABLE combo_models ADD COLUMN require_reasoning INTEGER
    CHECK (require_reasoning IN (0, 1));

ALTER TABLE combo_models ADD COLUMN required_efforts_json TEXT;

ALTER TABLE combo_models ADD COLUMN min_context_length INTEGER
    CHECK (min_context_length IS NULL OR min_context_length > 0);

ALTER TABLE combo_models ADD COLUMN default_effort TEXT;