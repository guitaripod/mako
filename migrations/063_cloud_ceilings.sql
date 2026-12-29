-- 063: Tailscode's ceilings fit under what Google and OpenAI may cost in a month, $20 each and shared with every app, of
-- which PixiePocket used $10.52 at Google in December 2026. With the defaults ($3, $20 and $50 a day) three days of free
-- pictures would have stopped PixiePocket's customers too. Raise them together with the limits at the two providers.
UPDATE apps SET image_guard = json_set(image_guard, '$.ceilings', json('{"free":1.0,"given":2.0,"all":5.0}')) WHERE app_id = 'tailscode' AND image_guard IS NOT NULL;
