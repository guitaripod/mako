-- 060: cloud pictures in Tailscode's Studio and the guard they run behind (P6.145, Midgar D91 and D92). A tenant with
-- apps.image_guard, a JSON object read by src/guard/policy.rs, has every picture checked before, while and after it is
-- painted, held in the wallet before anything is asked of a model, made one at a time and counted against daily
-- ceilings; what cannot be checked, counted or held is not painted. A tenant without it keeps the path it had, so
-- PixiePocket is unchanged until its own row gets one (P6.148). apps.picture_plans names the products that bring
-- pictures: a subscription's monthly helping and what one payment brings once.
--
-- picture_jobs is one row for each picture asked for, under the name the app gave it: its lease, what is held for it
-- and what came of it. The partial index lets a person have one under way at a time. picture_refusals keeps who, when
-- and which rule for 90 days, never the words or the picture. picture_closings is who is shut out, from one app or
-- from all ('*'), until when; NULL is until it is looked at. picture_people is what is remembered of a person:
-- the consent given, the free start, the device's answer and what used and refunded packs still owe. picture_banks holds
-- a subscription's unused pictures and whether a single payment brought its own. picture_guard_log is what was done by
-- hand. Times are Unix seconds.
--
-- Seeds the tenant tailscode: 21 credits a picture as PixiePocket has, one tier, no stored prompts, pictures deleted
-- after a day at the latest, three packs under com.guitaripod.tailscode.pictures. Its free start is given by the guard
-- and not at registration, so new_user_free_credits is 0. The ALTERs run once per database. Apply it before the code.
ALTER TABLE apps ADD COLUMN image_guard TEXT;
ALTER TABLE apps ADD COLUMN picture_plans TEXT;

CREATE TABLE IF NOT EXISTS picture_jobs (
    app_id TEXT NOT NULL,
    person TEXT NOT NULL,
    job_key TEXT NOT NULL,
    user_id TEXT NOT NULL,
    request_hash TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('generation', 'edit')),
    state TEXT NOT NULL CHECK (state IN ('painting', 'returning', 'done', 'refused', 'failed')),
    attempt INTEGER NOT NULL DEFAULT 1,
    images INTEGER NOT NULL,
    resolution TEXT NOT NULL,
    units INTEGER NOT NULL,
    class TEXT,
    lease_until INTEGER NOT NULL,
    started_at INTEGER NOT NULL,
    finished_at INTEGER,
    bank TEXT,
    bank_held INTEGER NOT NULL DEFAULT 0,
    credits_held INTEGER NOT NULL DEFAULT 0,
    spend_day TEXT,
    spend_held INTEGER NOT NULL DEFAULT 0,
    micro_usd INTEGER NOT NULL DEFAULT 0,
    outcome TEXT,
    reason TEXT,
    pictures TEXT,
    served_by TEXT,
    PRIMARY KEY (app_id, person, job_key)
);

CREATE UNIQUE INDEX IF NOT EXISTS picture_jobs_one_at_a_time ON picture_jobs(app_id, person) WHERE state = 'painting';
CREATE INDEX IF NOT EXISTS picture_jobs_by_person ON picture_jobs(app_id, person, started_at);
CREATE INDEX IF NOT EXISTS picture_jobs_by_user ON picture_jobs(user_id);
CREATE INDEX IF NOT EXISTS picture_jobs_unsettled ON picture_jobs(lease_until)
    WHERE state IN ('painting', 'returning') OR bank_held > 0 OR credits_held > 0 OR spend_held > 0;
CREATE INDEX IF NOT EXISTS picture_jobs_by_day ON picture_jobs(started_at);

CREATE TABLE IF NOT EXISTS picture_refusals (
    id TEXT PRIMARY KEY,
    app_id TEXT NOT NULL,
    person TEXT NOT NULL,
    at INTEGER NOT NULL,
    stage TEXT NOT NULL CHECK (stage IN ('before', 'while', 'after')),
    reason TEXT NOT NULL,
    clear INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS picture_refusals_by_person ON picture_refusals(person, at);
CREATE INDEX IF NOT EXISTS picture_refusals_by_time ON picture_refusals(at);

CREATE TABLE IF NOT EXISTS picture_closings (
    person TEXT NOT NULL,
    app_id TEXT NOT NULL,
    until INTEGER,
    for_good INTEGER NOT NULL DEFAULT 0,
    reason TEXT NOT NULL,
    by_whom TEXT NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY (person, app_id)
);

CREATE TABLE IF NOT EXISTS picture_people (
    app_id TEXT NOT NULL,
    person TEXT NOT NULL,
    consent INTEGER NOT NULL DEFAULT 0,
    consent_at INTEGER,
    welcome TEXT,
    welcome_at INTEGER,
    device TEXT,
    device_at INTEGER,
    device_wanted TEXT,
    sandbox_spent INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (app_id, person)
);

CREATE TABLE IF NOT EXISTS picture_sandbox (
    app_id TEXT NOT NULL,
    transaction_id TEXT NOT NULL,
    person TEXT NOT NULL,
    credits INTEGER NOT NULL,
    PRIMARY KEY (app_id, transaction_id)
);

CREATE INDEX IF NOT EXISTS picture_sandbox_by_person ON picture_sandbox(person);

CREATE TABLE IF NOT EXISTS picture_debts (
    app_id TEXT NOT NULL,
    transaction_id TEXT NOT NULL,
    person TEXT NOT NULL,
    owed INTEGER NOT NULL,
    paid INTEGER NOT NULL DEFAULT 0,
    at INTEGER NOT NULL,
    PRIMARY KEY (app_id, transaction_id)
);

CREATE INDEX IF NOT EXISTS picture_debts_by_person ON picture_debts(person);

CREATE TABLE IF NOT EXISTS picture_banks (
    app_id TEXT NOT NULL,
    source TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('monthly', 'once')),
    person TEXT NOT NULL,
    pictures INTEGER NOT NULL,
    granted_through INTEGER NOT NULL,
    PRIMARY KEY (app_id, source)
);

CREATE INDEX IF NOT EXISTS picture_banks_by_person ON picture_banks(person);

CREATE TABLE IF NOT EXISTS picture_guard_log (
    id TEXT PRIMARY KEY,
    at INTEGER NOT NULL,
    app_id TEXT NOT NULL,
    person TEXT NOT NULL,
    what TEXT NOT NULL,
    by_whom TEXT NOT NULL,
    note TEXT NOT NULL DEFAULT ''
);

INSERT OR IGNORE INTO apps
  (app_id, name, enabled, apple_team_id, apple_app_bundle_id, enabled_capabilities, new_user_free_credits,
   premium_entitlement, store_prompts, store_images, strict_purchases, strict_premium, purge_expired_images,
   registry_slug, store_product_prefix, credits_per_edit, image_guard, picture_plans)
VALUES
  ('tailscode', 'Tailscode', 1, 'P4DQK6SRKR', 'com.guitaripod.tailscode', 'image.generate,image.edit', 0,
   'pro', 0, 1, 1, 1, 1,
   'tailscode', 'com.guitaripod.tailscode.pictures.', 21,
   '{"consent":1,"device":true,"welcome":{"pictures":5}}',
   '{"monthly":{"pictures":20,"keep":60,"products":["com.guitaripod.tailscode.pro.yearly","com.guitaripod.tailscode.pro.monthly"]},"once":{"pictures":50,"products":["com.guitaripod.tailscode.pro.once","com.guitaripod.tailscode.pro"]}}');

INSERT OR REPLACE INTO image_tiers (app_id, tier, edits, chain) VALUES
  ('tailscode', 'standard', 1, '["gemini-nano-banana-3", "gemini-nano-banana-2.1", "gpt-image-2:medium"]');

INSERT OR REPLACE INTO credit_packs (app_id, pack_id, name, credits, bonus_credits, price_usd_cents, description, sort_order) VALUES
  ('tailscode', '10', '10 pictures', 210, 0, 299, '10 cloud pictures', 0),
  ('tailscode', '40', '40 pictures', 840, 0, 999, '40 cloud pictures', 1),
  ('tailscode', '120', '120 pictures', 2520, 0, 2499, '120 cloud pictures', 2);
