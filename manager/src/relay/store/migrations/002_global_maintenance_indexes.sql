DROP INDEX messages_expiry;
CREATE INDEX messages_expiry
ON messages(expires_at_ms, created_at_ms, tenant_id, message_id)
WHERE status IN ('queued','accepted','held','unknown');

DROP INDEX messages_gc;
CREATE INDEX messages_gc
ON messages(updated_at_ms, tenant_id, message_id)
WHERE status IN ('delivered','read','refused','denied','dropped','expired');
