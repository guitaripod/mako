-- 052: realtime sessions are billed by the second (Midgar D56). A tenant's talk time is carried between sessions in
-- realtime_carry until it makes a whole credit, sessions record the seconds talked and the seconds the connection to
-- the provider stayed open, and a tenant may have a daily ceiling on what its open connections cost (Psybeam 5 dollars).
CREATE TABLE IF NOT EXISTS realtime_carry (
    app_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    seconds INTEGER NOT NULL DEFAULT 0,
    updated_at TIMESTAMP,
    PRIMARY KEY (app_id, user_id)
);
ALTER TABLE realtime_sessions ADD COLUMN actual_seconds INTEGER;
ALTER TABLE realtime_sessions ADD COLUMN connected_seconds INTEGER;
ALTER TABLE apps ADD COLUMN realtime_daily_micro_usd INTEGER;
UPDATE apps SET realtime_daily_micro_usd = 5000000 WHERE app_id = 'psybeam';
