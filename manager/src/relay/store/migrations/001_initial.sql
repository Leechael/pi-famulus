CREATE TABLE tenants (
    id TEXT PRIMARY KEY,
    created_at_ms INTEGER NOT NULL
);
CREATE TABLE devices (
    tenant_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    active_connection_id TEXT,
    active_generation INTEGER NOT NULL DEFAULT 0,
    active_nonce BLOB,
    credential_not_after_ms INTEGER NOT NULL,
    online INTEGER NOT NULL DEFAULT 0,
    connected_at_ms INTEGER,
    last_seen_at_ms INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, device_id),
    FOREIGN KEY (tenant_id) REFERENCES tenants(id)
);
CREATE TABLE sessions (
    tenant_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    owner_device_id TEXT NOT NULL,
    name TEXT,
    harness TEXT NOT NULL,
    metadata_json TEXT NOT NULL,
    online INTEGER NOT NULL DEFAULT 0,
    last_seen_at_ms INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, session_id),
    FOREIGN KEY (tenant_id, owner_device_id) REFERENCES devices(tenant_id, device_id)
);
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
    PRIMARY KEY (tenant_id, message_id),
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
    receipt_claim_generation INTEGER,
    receipt_claim_nonce BLOB,
    FOREIGN KEY (tenant_id, message_id) REFERENCES messages(tenant_id, message_id) ON DELETE CASCADE
);
CREATE INDEX messages_replay_device ON messages(tenant_id, to_device_id, created_at_ms, message_id)
WHERE status IN ('queued','accepted','held','unknown');
CREATE INDEX messages_fifo_session ON messages(tenant_id, to_session_id, created_at_ms, message_id)
WHERE status IN ('queued','accepted','held','unknown');
CREATE INDEX messages_capacity ON messages(tenant_id, to_session_id)
WHERE status IN ('queued','accepted','held','unknown');
CREATE INDEX messages_expiry ON messages(tenant_id, expires_at_ms, created_at_ms, message_id)
WHERE status IN ('queued','accepted','held','unknown');
CREATE INDEX messages_gc ON messages(tenant_id, updated_at_ms)
WHERE status IN ('delivered','read','refused','denied','dropped','expired');
CREATE INDEX messages_receipt_origin ON messages(tenant_id, origin_device_id, message_id, receipt_cursor_event_id);
CREATE INDEX message_events_by_message ON message_events(tenant_id, message_id, id);
CREATE INDEX sessions_online ON sessions(tenant_id, session_id) WHERE online = 1;
