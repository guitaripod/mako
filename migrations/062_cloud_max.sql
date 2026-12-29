-- 062: Tailscode's Cloud gets the Max tier PixiePocket has, five pictures' worth each, and everybody new gets one of them
-- free beside the five ordinary pictures (D93). picture_people.taste is what is left of that: pictures' worth that only a
-- Max picture can use, given with the free start and never again. welcome.max in the guard says how much it is; it has to
-- match the tier's edits. Apply it before the code: until the new code runs, the guard cannot be read and nothing is
-- painted for tailscode, which is not open yet. The ALTER runs once per database.
ALTER TABLE picture_people ADD COLUMN taste INTEGER NOT NULL DEFAULT 0;

INSERT OR IGNORE INTO image_tiers (app_id, tier, edits, chain)
VALUES ('tailscode', 'max', 5, '["gpt-image-2.6-sunburst:high","gemini-3-pro-image"]');

UPDATE apps SET image_guard = json_set(image_guard, '$.welcome.max', 5) WHERE app_id = 'tailscode' AND image_guard IS NOT NULL;
