-- Migration 0003: enforce unique (network_id, msgid) for IRCv3 msgid deduplication.

DELETE FROM messages
WHERE msgid IS NOT NULL
  AND id NOT IN (
      SELECT MIN(id)
      FROM messages
      WHERE msgid IS NOT NULL
      GROUP BY network_id, msgid
  );

DROP INDEX IF EXISTS idx_messages_network_msgid;

CREATE UNIQUE INDEX IF NOT EXISTS idx_messages_network_msgid
    ON messages(network_id, msgid)
    WHERE msgid IS NOT NULL;

UPDATE targets
SET last_message_id = (
    SELECT MAX(id) FROM messages WHERE target_id = targets.id
);
