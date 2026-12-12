-- Migration 0002: secondary indexes for retention pruning and BeforeId/AfterId pagination.

CREATE INDEX IF NOT EXISTS idx_messages_ts
    ON messages (ts_ms);

CREATE INDEX IF NOT EXISTS idx_messages_target_id
    ON messages (target_id, id DESC);
