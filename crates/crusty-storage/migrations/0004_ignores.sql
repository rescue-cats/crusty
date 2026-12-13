-- 0004_ignores.sql: Persistent per-network ignore patterns (nick or nick!user@host masks).

CREATE TABLE IF NOT EXISTS ignores (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    network_id  INTEGER NOT NULL REFERENCES networks(id) ON DELETE CASCADE,
    pattern     TEXT NOT NULL COLLATE NOCASE,
    created_at  INTEGER NOT NULL,
    UNIQUE(network_id, pattern)
);

CREATE INDEX IF NOT EXISTS idx_ignores_network ON ignores(network_id);
