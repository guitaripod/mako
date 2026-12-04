-- A person's lock gains a scope so an alias call (a picked photo's ideas) never refuses the edit started on the same
-- photo. Existing rows are generation locks; the default keeps a worker still on the old code inserting them.

CREATE TABLE user_locks_scoped (
    app_id TEXT NOT NULL DEFAULT 'pixie',
    user_id TEXT NOT NULL,
    scope TEXT NOT NULL DEFAULT 'generation',
    acquired_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (app_id, user_id, scope)
);

INSERT INTO user_locks_scoped (app_id, user_id, scope, acquired_at)
    SELECT app_id, user_id, 'generation', acquired_at FROM user_locks;

DROP TABLE user_locks;
ALTER TABLE user_locks_scoped RENAME TO user_locks;

CREATE INDEX IF NOT EXISTS idx_user_locks_acquired_at ON user_locks(acquired_at);
