-- Crusty Storage Initial Schema (v1)
-- Forward-only migration; applied inside a transaction.

CREATE TABLE IF NOT EXISTS networks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE,
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS targets (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    network_id INTEGER NOT NULL REFERENCES networks(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    display_name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('channel', 'query', 'server')),
    last_message_id INTEGER,
    UNIQUE(network_id, name)
);

CREATE INDEX IF NOT EXISTS idx_targets_network ON targets(network_id);

CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    network_id INTEGER NOT NULL REFERENCES networks(id) ON DELETE CASCADE,
    target_id INTEGER NOT NULL REFERENCES targets(id) ON DELETE CASCADE,
    ts_ms INTEGER NOT NULL,
    msgid TEXT,
    kind TEXT NOT NULL CHECK (kind IN (
        'privmsg', 'notice', 'action', 'join', 'part',
        'quit', 'nick', 'topic', 'mode', 'kick'
    )),
    sender_nick TEXT,
    sender_mask TEXT,
    account TEXT,
    body TEXT NOT NULL,
    tags_json TEXT,
    is_highlight INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_messages_target_ts_id
    ON messages(target_id, ts_ms, id);

CREATE INDEX IF NOT EXISTS idx_messages_network_msgid
    ON messages(network_id, msgid)
    WHERE msgid IS NOT NULL;

CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    body,
    sender_nick,
    content='messages',
    content_rowid='id'
);

CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, body, sender_nick)
    VALUES (new.id, new.body, COALESCE(new.sender_nick, ''));
END;

CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, body, sender_nick)
    VALUES ('delete', old.id, old.body, COALESCE(old.sender_nick, ''));
END;

CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, body, sender_nick)
    VALUES ('delete', old.id, old.body, COALESCE(old.sender_nick, ''));
    INSERT INTO messages_fts(rowid, body, sender_nick)
    VALUES (new.id, new.body, COALESCE(new.sender_nick, ''));
END;

CREATE TABLE IF NOT EXISTS read_markers (
    network_id INTEGER NOT NULL REFERENCES networks(id) ON DELETE CASCADE,
    target_id INTEGER NOT NULL REFERENCES targets(id) ON DELETE CASCADE,
    last_read_ts_ms INTEGER NOT NULL,
    last_read_msg_id INTEGER,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (network_id, target_id)
);
