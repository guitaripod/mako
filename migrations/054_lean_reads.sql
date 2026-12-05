-- 054: indexes for what the crons and the hourly metrics read most. The realtime refund sweep and the wallet move
-- sweep look only at their few open rows, the AI metrics read a date range of chat_requests (usage_records already
-- has its created_at index), and the test-user filter reads only the users marked test.
CREATE INDEX IF NOT EXISTS idx_realtime_sessions_unsettled ON realtime_sessions(created_at) WHERE settled = 0;
CREATE INDEX IF NOT EXISTS idx_wallet_links_moving ON wallet_links(linked_at) WHERE state = 'moving';
CREATE INDEX IF NOT EXISTS idx_chat_requests_created ON chat_requests(created_at);
CREATE INDEX IF NOT EXISTS idx_users_test ON users(id) WHERE test = 1;
