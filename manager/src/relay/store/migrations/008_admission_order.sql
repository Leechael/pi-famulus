-- Deliver in the order the relay admitted messages. `created_at_ms` is the
-- trusted store time: it repeats within a millisecond and for as long as the
-- clock is behind its floor, and the message id that broke such a tie is
-- chosen by the sender.
CREATE TABLE message_admission (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    -- The last sequence handed out. It only grows, so the sequence of a
    -- collected message is not handed out again.
    last_seq INTEGER NOT NULL CHECK (last_seq >= 0)
);

-- 0 marks a row that was given no sequence. The unique index below refuses a
-- second one.
ALTER TABLE messages ADD COLUMN admission_seq INTEGER NOT NULL DEFAULT 0;

-- Messages admitted before this migration keep the order they were offered in.
UPDATE messages SET admission_seq = ranked.seq
  FROM (
    SELECT rowid AS message_rowid,
           ROW_NUMBER() OVER (
               ORDER BY created_at_ms, message_id, origin_device_id, tenant_id
           ) AS seq
      FROM messages
  ) AS ranked
 WHERE messages.rowid = ranked.message_rowid;

INSERT INTO message_admission
VALUES (1, (SELECT COALESCE(MAX(admission_seq), 0) FROM messages));

CREATE UNIQUE INDEX messages_admission_seq ON messages(admission_seq);

DROP INDEX messages_replay_device;
CREATE INDEX messages_replay_device ON messages(tenant_id, to_device_id, admission_seq)
WHERE status IN ('queued','accepted','held','unknown');

-- Its only reader was the per-session order check of a claim path that no
-- longer exists.
DROP INDEX messages_fifo_session;
