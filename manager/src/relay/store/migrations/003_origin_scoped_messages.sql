-- MD3: the adapter runs this only after proving all legacy domain tables empty.
DROP TABLE message_events;
DROP TABLE messages;

-- Store-local trusted wall-clock floor, durable even on a domain refusal.
CREATE TABLE trusted_store_time (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    floor_ms INTEGER NOT NULL CHECK (floor_ms >= 0)
);
INSERT INTO trusted_store_time VALUES (1, 0);

CREATE TABLE device_manifests (
    tenant_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    sequence BLOB NOT NULL CHECK (length(sequence) = 8),
    signed_expires_at_ms INTEGER NOT NULL,
    signed_bytes BLOB NOT NULL CHECK (length(signed_bytes) > 0),
    signer_credential BLOB NOT NULL CHECK (length(signer_credential) > 0),
    signer_not_before_ms INTEGER NOT NULL,
    signer_not_after_ms INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, device_id),
    FOREIGN KEY (tenant_id, device_id) REFERENCES devices(tenant_id, device_id)
);
CREATE INDEX sessions_manifest_online ON sessions(tenant_id, owner_device_id) WHERE online = 1;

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
    sender_not_before_ms INTEGER NOT NULL,
    sender_credential BLOB NOT NULL CHECK (length(sender_credential) > 0),
    signed_created_at_ms INTEGER NOT NULL,
    signed_expires_at_ms INTEGER NOT NULL,
    receipt_deadline_ms INTEGER NOT NULL,
    envelope_commitment BLOB NOT NULL CHECK (length(envelope_commitment) = 32),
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
    recipient_proof BLOB,
    receipt_claim_generation INTEGER,
    receipt_claim_nonce BLOB,
    CHECK (
      (status IN ('delivered','read')
          AND recipient_proof IS NOT NULL AND length(recipient_proof) > 0)
      OR (status IN ('queued','accepted','held','unknown','refused','denied','dropped','expired')
          AND recipient_proof IS NULL)
    ),
    FOREIGN KEY (tenant_id, origin_device_id, message_id) REFERENCES messages(tenant_id, origin_device_id, message_id) ON DELETE CASCADE
);
CREATE INDEX messages_replay_device ON messages(tenant_id, to_device_id, created_at_ms, message_id, origin_device_id)
WHERE status IN ('queued','accepted','held','unknown');
CREATE INDEX messages_fifo_session ON messages(tenant_id, to_session_id, created_at_ms, message_id, origin_device_id)
WHERE status IN ('queued','accepted','held','unknown');
CREATE INDEX messages_capacity ON messages(tenant_id, to_session_id)
WHERE status IN ('queued','accepted','held','unknown');
CREATE INDEX messages_receipt_origin ON messages(tenant_id, origin_device_id, message_id, receipt_cursor_event_id);
CREATE INDEX messages_active_delivery_claim ON messages(tenant_id, to_device_id, delivery_claim_generation, delivery_claim_nonce)
WHERE delivery_claim_generation IS NOT NULL;
CREATE INDEX message_events_by_message ON message_events(tenant_id, origin_device_id, message_id, id);
CREATE INDEX message_events_active_receipt_claim ON message_events(tenant_id, origin_device_id, receipt_claim_generation, receipt_claim_nonce)
WHERE receipt_claim_generation IS NOT NULL;
CREATE INDEX message_events_unclaimed_receipt ON message_events(tenant_id, origin_device_id, id)
WHERE receipt_claim_generation IS NULL;
CREATE INDEX messages_expiry
ON messages(expires_at_ms, created_at_ms, tenant_id, message_id, origin_device_id)
WHERE status IN ('queued','accepted','held','unknown');

CREATE INDEX messages_gc
ON messages(updated_at_ms, tenant_id, message_id, origin_device_id)
WHERE status IN ('delivered','read','refused','denied','dropped','expired');
