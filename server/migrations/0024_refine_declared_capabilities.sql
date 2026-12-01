-- 0024_refine_declared_capabilities: the backfill now matches the reader (D67).
--
-- 0023 copied the model-level OpenRouter claim onto its offerings with a
-- simpler rule than the Rust reader uses: it set `reasoning` but left
-- `efforts_json` and `default_effort` NULL. That made an OpenRouter offering
-- advertise `{"supported": true}` where `catalog::capabilities::
-- declared_from_params` would have said `{"supported": true, "efforts":
-- ["off"], "default_effort": "medium"}` — two answers for one document.
--
-- This migration fills the two columns for `declared` rows that came from an
-- OpenRouter model document, using exactly the reader's rules:
--
--   * `reasoning` or `include_reasoning` present  -> efforts = ["off"]
--     (the body is forwarded untouched, so a caller can ask for no reasoning)
--   * `reasoning_effort`, `reasoning.max_tokens`, or `verbosity` present
--     -> default_effort = 'medium' (OpenAI's documented default)
--
-- Only rows with a NULL value are touched, so a provider's later, more
-- specific declaration and every `manual`/`observed` row stay as they are.

UPDATE offering_capabilities
SET efforts_json = '["off"]'
WHERE source = 'declared'
  AND efforts_json IS NULL
  AND EXISTS (
    SELECT 1
    FROM offerings o
    JOIN models m ON m.id = o.model_id
    WHERE o.id = offering_capabilities.offering_id
      AND (m.capabilities_json LIKE '%"include_reasoning"%'
           OR m.capabilities_json LIKE '%"reasoning"%')
  );

UPDATE offering_capabilities
SET default_effort = 'medium'
WHERE source = 'declared'
  AND default_effort IS NULL
  AND EXISTS (
    SELECT 1
    FROM offerings o
    JOIN models m ON m.id = o.model_id
    WHERE o.id = offering_capabilities.offering_id
      AND (m.capabilities_json LIKE '%"reasoning_effort"%'
           OR m.capabilities_json LIKE '%"reasoning.max_tokens"%'
           OR m.capabilities_json LIKE '%"verbosity"%')
  );