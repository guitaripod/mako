-- 064: everybody new in Tailscode's Cloud gets one Max picture and no ordinary ones (D94). It is the best the app can make,
-- it costs me about 5 cents a person where the five ordinary ones and the Max one cost 21, and the pictures after it are Pro's
-- or a pack's. Apply it after the code: the code before it read no ordinary pictures as no free start at all.
UPDATE apps SET image_guard = json_set(image_guard, '$.welcome.pictures', 0) WHERE app_id = 'tailscode' AND image_guard IS NOT NULL;
