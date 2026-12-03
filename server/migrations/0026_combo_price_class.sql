-- 0026_combo_price_class: a free/paid filter for rule-based combo pools.
--
-- `price_class` narrows a `pool = 'all'` combo by the offering's price:
-- `free` keeps only offerings with a known zero price, `paid` keeps only
-- offerings with a known non-zero price, and `any` (the default) does not
-- filter. An offering with no price row, an all-NULL row, or a variable price
-- is neither free nor paid and is excluded from both. Explicit member lists
-- keep `any`; they choose offerings by id and the server rejects the other
-- values.
--
-- The class counts as a constraint: a catalog pool with only `price_class`
-- set is allowed, so a free-only combo needs no dummy quality or price cap.

ALTER TABLE combo_models
    ADD COLUMN price_class TEXT NOT NULL DEFAULT 'any'
    CHECK (price_class IN ('any', 'free', 'paid'));
