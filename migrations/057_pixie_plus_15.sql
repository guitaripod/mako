-- 057: PixiePocket Plus drops from $6.99 for 60 edits a week to $1.99 for 15 (ASC price from 2026-12-15).
-- Apply only once the PixiePocket build that says "15 edits every week" is live on the App Store; until then
-- the live app promises 60 and mako keeps granting 60. Safe to repeat.
UPDATE apps SET premium_weekly_edits = 15 WHERE app_id = 'pixie';
