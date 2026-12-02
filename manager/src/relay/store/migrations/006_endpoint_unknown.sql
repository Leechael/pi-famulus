-- Preserve an explicit endpoint outcome independently of inbox expiry. Legacy
-- live rows used the same inference; materialize it before future time advances.
ALTER TABLE endpoint_inbox ADD COLUMN unknown INTEGER NOT NULL DEFAULT 0
    CHECK(unknown IN (0, 1));
UPDATE endpoint_inbox SET unknown = 1
 WHERE submission IS NULL AND receipt IS NULL
   AND expires_at_ms > (SELECT floor_ms FROM trusted_store_time WHERE singleton = 1);
