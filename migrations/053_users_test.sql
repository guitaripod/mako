-- 053: a user that ever called with X-Midgar-Test: 1 (a simulator, debug, Xcode or TestFlight install, or a founder
-- tool, as the gateway decides) is a test user, and the business metrics leave its requests out.
ALTER TABLE users ADD COLUMN test INTEGER NOT NULL DEFAULT 0;
