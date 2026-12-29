-- 061: the guard's checks for a tenant that keeps its own way of painting and being paid (Midgar D92, P6.148).
--
-- image_checks holds the same JSON as image_guard, of which only the checks' numbers, the strikes and `device` count
-- (`src/guard/lookout.rs`). Empty means no checks, which is every tenant but PixiePocket. A tenant behind the guard
-- itself (image_guard) needs none.

ALTER TABLE apps ADD COLUMN image_checks TEXT NOT NULL DEFAULT '';

UPDATE apps SET image_checks = '{"device":true}' WHERE app_id = 'pixie';
