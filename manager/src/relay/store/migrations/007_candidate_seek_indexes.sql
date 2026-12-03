CREATE INDEX endpoint_inbox_replay_owner
ON endpoint_inbox(tenant_id, owner_device_id, position)
WHERE submission IS NOT NULL;
