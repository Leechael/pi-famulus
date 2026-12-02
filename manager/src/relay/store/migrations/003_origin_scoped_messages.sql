-- MD3: the adapter runs this only after proving all legacy domain tables empty.
DROP TABLE message_events;
DROP TABLE messages;
CREATE TABLE messages (
    tenant_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    origin_device_id TEXT NOT NULL,
    to_session_id TEXT NOT NULL,
    to_device_id TEXT NOT NULL,
    from_session TEXT,
    reply_to TEXT,
    from_mode TEXT NOT NULL,
    payload BLOB NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('queued','accepted','held','unknown','delivered','read','refused','denied','dropped','expired')),
    sender_not_after_ms INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    delivery_claim_generation INTEGER,
    delivery_claim_nonce BLOB,
    delivery_written_at_ms INTEGER,
    receipt_cursor_event_id INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (tenant_id, origin_device_id, message_id),
    FOREIGN KEY (tenant_id, origin_device_id) REFERENCES devices(tenant_id, device_id),
    FOREIGN KEY (tenant_id, to_device_id) REFERENCES devices(tenant_id, device_id),
    FOREIGN KEY (tenant_id, to_session_id) REFERENCES sessions(tenant_id, session_id),
    FOREIGN KEY (tenant_id, from_session) REFERENCES sessions(tenant_id, session_id)
);
CREATE TABLE message_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    tenant_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    status TEXT NOT NULL,
    actor_device_id TEXT,
    detail_json TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    origin_device_id TEXT NOT NULL,
    recipient_proof BLOB CHECK (recipient_proof IS NULL OR length(recipient_proof) > 0),
    receipt_claim_generation INTEGER,
    receipt_claim_nonce BLOB,
    FOREIGN KEY (tenant_id, origin_device_id, message_id) REFERENCES messages(tenant_id, origin_device_id, message_id) ON DELETE CASCADE
);
CREATE INDEX messages_replay_device ON messages(tenant_id, to_device_id, created_at_ms, message_id, origin_device_id)
WHERE status IN ('queued','accepted','held','unknown');
CREATE INDEX messages_fifo_session ON messages(tenant_id, to_session_id, created_at_ms, message_id, origin_device_id)
WHERE status IN ('queued','accepted','held','unknown');
CREATE INDEX messages_capacity ON messages(tenant_id, to_session_id)
WHERE status IN ('queued','accepted','held','unknown');
CREATE INDEX messages_expiry ON messages(tenant_id, expires_at_ms, created_at_ms, message_id, origin_device_id)
WHERE status IN ('queued','accepted','held','unknown');
CREATE INDEX messages_gc ON messages(tenant_id, updated_at_ms)
WHERE status IN ('delivered','read','refused','denied','dropped','expired');
CREATE INDEX messages_receipt_origin ON messages(tenant_id, origin_device_id, message_id, receipt_cursor_event_id);
CREATE INDEX message_events_by_message ON message_events(tenant_id, origin_device_id, message_id, id);
DROP INDEX messages_expiry;
CREATE INDEX messages_expiry
ON messages(expires_at_ms, created_at_ms, tenant_id, message_id, origin_device_id)
WHERE status IN ('queued','accepted','held','unknown');

DROP INDEX messages_gc;
CREATE INDEX messages_gc
ON messages(updated_at_ms, tenant_id, message_id, origin_device_id)
WHERE status IN ('delivered','read','refused','denied','dropped','expired');
