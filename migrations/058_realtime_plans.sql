-- 058: Psybeam plans (Midgar D67). An auto-renewable plan includes talk minutes for each period it is paid for:
-- Psybeam Weekly 120 minutes a week, Psybeam Monthly 400 minutes a month (`apps.realtime_plan_minutes`, product id
-- to minutes). A session claims its minutes from the plan before credits; usage is kept per subscription period
-- (`<original transaction id>:<period end ms>`), so it refills at each renewal and a buyer's devices share it.
-- `realtime_sessions.plan_period` names the period a session was paid from (NULL: paid in credits).
-- The realtime ceiling rises from $5 to $20 a day, because subscribers' sessions count against it too.
-- Safe to apply before the code that reads it: no plan is sold until the app build that offers one is live.

ALTER TABLE apps ADD COLUMN realtime_plan_minutes TEXT;

CREATE TABLE IF NOT EXISTS realtime_plan_usage (
    app_id TEXT NOT NULL,
    period TEXT NOT NULL,
    product_id TEXT NOT NULL,
    limit_minutes INTEGER NOT NULL,
    used_minutes INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (app_id, period)
);

ALTER TABLE realtime_sessions ADD COLUMN plan_period TEXT;

UPDATE apps
SET realtime_plan_minutes = '{"com.guitaripod.psybeam.plan.week":120,"com.guitaripod.psybeam.plan.month":400}',
    realtime_daily_micro_usd = 20000000
WHERE app_id = 'psybeam';
