-- 055: the wallet residue sweep reads only the links that may hold residue. credits_waiting mirrors whether the
-- link's user_credits row holds credits (balance > 0); the triggers below keep it exact on every write to either
-- table, so the sweep's candidates come from a partial index instead of a join over every linked user on each cron
-- run. A migration that rebuilds user_credits or wallet_links must create these triggers again.
ALTER TABLE wallet_links ADD COLUMN credits_waiting INTEGER NOT NULL DEFAULT 0;

UPDATE wallet_links SET credits_waiting = COALESCE(
    (SELECT c.balance > 0 FROM user_credits c WHERE c.app_id = wallet_links.app_id AND c.user_id = wallet_links.user_id), 0);

CREATE TRIGGER IF NOT EXISTS user_credits_waiting_insert AFTER INSERT ON user_credits
BEGIN
    UPDATE wallet_links SET credits_waiting = (NEW.balance > 0)
    WHERE app_id = NEW.app_id AND user_id = NEW.user_id AND credits_waiting IS NOT (NEW.balance > 0);
END;

CREATE TRIGGER IF NOT EXISTS user_credits_waiting_update AFTER UPDATE ON user_credits
WHEN (OLD.balance > 0) IS NOT (NEW.balance > 0) OR OLD.app_id IS NOT NEW.app_id OR OLD.user_id IS NOT NEW.user_id
BEGIN
    UPDATE wallet_links SET credits_waiting = 0
    WHERE app_id = OLD.app_id AND user_id = OLD.user_id AND (OLD.app_id IS NOT NEW.app_id OR OLD.user_id IS NOT NEW.user_id);
    UPDATE wallet_links SET credits_waiting = (NEW.balance > 0)
    WHERE app_id = NEW.app_id AND user_id = NEW.user_id;
END;

CREATE TRIGGER IF NOT EXISTS user_credits_waiting_delete AFTER DELETE ON user_credits
BEGIN
    UPDATE wallet_links SET credits_waiting = 0 WHERE app_id = OLD.app_id AND user_id = OLD.user_id AND credits_waiting <> 0;
END;

CREATE TRIGGER IF NOT EXISTS wallet_links_waiting_insert AFTER INSERT ON wallet_links
BEGIN
    UPDATE wallet_links SET credits_waiting = COALESCE(
        (SELECT c.balance > 0 FROM user_credits c WHERE c.app_id = NEW.app_id AND c.user_id = NEW.user_id), 0)
    WHERE app_id = NEW.app_id AND user_id = NEW.user_id;
END;

CREATE INDEX IF NOT EXISTS idx_wallet_links_residue ON wallet_links(linked_at, user_id)
    WHERE state = 'linked' AND (credits_waiting = 1 OR residue_pending IS NOT NULL);
