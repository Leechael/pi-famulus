-- Explicit tenant-authorized plaintext. Never put endpoint URLs, secrets or
-- HTTP auth material here. Device messages keep using the opaque inbox.
CREATE TABLE endpoint_directory (
    tenant_id TEXT NOT NULL,
    owner_device_id TEXT NOT NULL,
    endpoint_id TEXT NOT NULL,
    endpoint_generation TEXT NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, owner_device_id, endpoint_id),
    FOREIGN KEY (tenant_id, owner_device_id) REFERENCES device_manifests(tenant_id, device_id)
) WITHOUT ROWID;
CREATE INDEX endpoint_directory_expiry ON endpoint_directory(expires_at_ms);

CREATE TABLE endpoint_inbox (
    position INTEGER PRIMARY KEY,
    tenant_id TEXT NOT NULL,
    owner_device_id TEXT NOT NULL,
    endpoint_id TEXT NOT NULL,
    endpoint_generation TEXT NOT NULL,
    origin_device_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    commitment BLOB NOT NULL CHECK(length(commitment) = 32),
    -- The labeled submission contains the exceptional plaintext body. It
    -- is cleared on settlement or expiry; the commitment retains dedup.
    submission TEXT,
    expires_at_ms INTEGER NOT NULL,
    claim_generation INTEGER,
    claim_connection BLOB,
    claim_nonce TEXT,
    receipt TEXT,
    UNIQUE(tenant_id, origin_device_id, message_id)
);
CREATE INDEX endpoint_inbox_fifo ON endpoint_inbox
    (tenant_id, owner_device_id, endpoint_id, endpoint_generation, position) WHERE submission IS NOT NULL;
CREATE INDEX endpoint_inbox_expiry ON endpoint_inbox(expires_at_ms);
CREATE INDEX endpoint_inbox_expiry_live ON endpoint_inbox(expires_at_ms)
    WHERE submission IS NOT NULL;
