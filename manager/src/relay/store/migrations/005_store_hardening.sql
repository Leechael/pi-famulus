-- Align event proof storage with MessageStatus::requires_recipient_proof and
-- add partial indexes for the relay's hot claim/maintenance paths.
ALTER TABLE message_events RENAME TO message_events_v4;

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
      (status IN ('delivered','read','refused')
          AND recipient_proof IS NOT NULL AND length(recipient_proof) > 0)
      OR (status IN ('queued','accepted','held','unknown','denied','dropped','expired')
          AND recipient_proof IS NULL)
    ),
    FOREIGN KEY (tenant_id, origin_device_id, message_id)
      REFERENCES messages(tenant_id, origin_device_id, message_id) ON DELETE CASCADE
);

INSERT INTO message_events(
    id, tenant_id, message_id, status, actor_device_id, detail_json, at_ms,
    origin_device_id, recipient_proof, receipt_claim_generation, receipt_claim_nonce
)
SELECT
    id, tenant_id, message_id, status, actor_device_id, detail_json, at_ms,
    origin_device_id,
    CASE WHEN status IN ('delivered','read','refused') THEN recipient_proof ELSE NULL END,
    receipt_claim_generation, receipt_claim_nonce
FROM message_events_v4;

DROP TABLE message_events_v4;

CREATE INDEX IF NOT EXISTS message_events_by_message
ON message_events(tenant_id, origin_device_id, message_id, id);
CREATE INDEX IF NOT EXISTS message_events_active_receipt_claim
ON message_events(tenant_id, origin_device_id, receipt_claim_generation, receipt_claim_nonce)
WHERE receipt_claim_generation IS NOT NULL;
CREATE INDEX IF NOT EXISTS message_events_unclaimed_receipt
ON message_events(tenant_id, origin_device_id, id)
WHERE receipt_claim_generation IS NULL;

CREATE INDEX IF NOT EXISTS messages_active_delivery_claim
ON messages(tenant_id, to_device_id, delivery_claim_generation, delivery_claim_nonce)
WHERE delivery_claim_generation IS NOT NULL;

CREATE INDEX IF NOT EXISTS endpoint_inbox_expiry_live
ON endpoint_inbox(expires_at_ms)
WHERE submission IS NOT NULL;
