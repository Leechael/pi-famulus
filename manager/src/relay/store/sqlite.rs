use super::*;
use crate::clock::Clock;
use rusqlite::{Connection, Error as SqlError, ErrorCode, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SCHEMA_VERSION: i64 = 3;
const ORIGIN_SCOPED_MESSAGES: &str = include_str!("migrations/003_origin_scoped_messages.sql");
const INITIAL_MIGRATION: &str = include_str!("migrations/001_initial.sql");
const GLOBAL_MAINTENANCE_INDEXES: &str =
    include_str!("migrations/002_global_maintenance_indexes.sql");
const BUSY_BACKOFFS_MS: [u64; 7] = [1, 2, 4, 8, 16, 32, 64];
const MAINTENANCE_BATCH_SIZE: i64 = 64;

// Keep these literal predicates in sync with the partial indexes in the migrations.
// Bound status parameters would prevent SQLite from matching those indexes.
macro_rules! undelivered_statuses {
    () => {
        "('queued','accepted','held','unknown')"
    };
}

pub(super) const EXPIRY_SQL: &str = concat!(
    "SELECT tenant_id, message_id, origin_device_id FROM messages
     WHERE status IN ",
    undelivered_statuses!(),
    " AND expires_at_ms <= ?1
     ORDER BY expires_at_ms, created_at_ms, tenant_id, message_id, origin_device_id LIMIT ?2",
);
pub(super) const GC_SQL: &str = "DELETE FROM messages WHERE rowid IN (
       SELECT rowid FROM messages
       WHERE status IN ('delivered','read','refused','denied','dropped','expired')
         AND updated_at_ms < ?1
       ORDER BY updated_at_ms, tenant_id, message_id, origin_device_id LIMIT ?2
     )";
const SESSION_BACKLOG_SQL: &str = concat!(
    "SELECT COUNT(*) FROM messages WHERE tenant_id = ?1 AND to_session_id = ?2
     AND status IN ",
    undelivered_statuses!(),
    " AND expires_at_ms > ?3",
);

struct ProcessLock {
    _file: File,
}

impl ProcessLock {
    fn acquire(path: &Path) -> Result<Self, StoreError> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .map_err(|_| StoreError::Unavailable)?;
        file.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => StoreError::Busy,
            std::fs::TryLockError::Error(_) => StoreError::Unavailable,
        })?;
        Ok(Self { _file: file })
    }
}

struct Inner {
    connection: Mutex<Connection>,
    _lock: Option<ProcessLock>,
}

#[derive(Clone)]
pub struct SqliteStore {
    inner: Arc<Inner>,
    clock: Clock,
    policy: Policy,
    retry_busy: bool,
}

impl SqliteStore {
    pub async fn open(
        path: impl AsRef<Path>,
        clock: Clock,
        policy: Policy,
    ) -> Result<Self, StoreError> {
        let path = canonical_database_path(path.as_ref())?;
        let opened = tokio::task::spawn_blocking(move || open_database(&path))
            .await
            .map_err(|_| StoreError::Unavailable)??;
        Ok(Self {
            inner: Arc::new(opened),
            clock,
            policy,
            retry_busy: true,
        })
    }

    #[cfg(test)]
    pub(super) async fn open_unlocked_for_test(
        path: impl AsRef<Path>,
        clock: Clock,
        policy: Policy,
    ) -> Result<Self, StoreError> {
        let path = canonical_database_path(path.as_ref())?;
        let opened = tokio::task::spawn_blocking(move || open_unlocked_database_for_test(&path))
            .await
            .map_err(|_| StoreError::Unavailable)??;
        Ok(Self {
            inner: Arc::new(opened),
            clock,
            policy,
            retry_busy: false,
        })
    }

    async fn run<T, F>(&self, operation: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: Fn(&mut Connection) -> Result<T, StoreError> + Send + 'static,
    {
        let inner = self.inner.clone();
        let retry_busy = self.retry_busy;
        tokio::task::spawn_blocking(move || {
            let mut connection = inner.connection.lock().map_err(|_| StoreError::Corrupt)?;
            if retry_busy {
                run_with_busy_retry(&mut connection, operation)
            } else {
                operation(&mut connection)
            }
        })
        .await
        .map_err(|_| StoreError::Unavailable)?
    }
}

fn run_with_busy_retry<T, F>(connection: &mut Connection, operation: F) -> Result<T, StoreError>
where
    F: Fn(&mut Connection) -> Result<T, StoreError>,
{
    for delay_ms in BUSY_BACKOFFS_MS {
        match operation(connection) {
            Err(StoreError::Busy) => std::thread::sleep(Duration::from_millis(delay_ms)),
            result => return result,
        }
    }
    operation(connection)
}

fn canonical_database_path(path: &Path) -> Result<PathBuf, StoreError> {
    if std::fs::symlink_metadata(path).is_ok() {
        return std::fs::canonicalize(path).map_err(|_| StoreError::Unavailable);
    }
    let file_name = path.file_name().ok_or(StoreError::InvalidInput)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let parent = match parent {
        Some(parent) => parent.to_path_buf(),
        None => std::env::current_dir().map_err(|_| StoreError::Unavailable)?,
    };
    std::fs::create_dir_all(&parent).map_err(|_| StoreError::Unavailable)?;
    let parent = std::fs::canonicalize(parent).map_err(|_| StoreError::Unavailable)?;
    Ok(parent.join(file_name))
}

fn open_database(path: &Path) -> Result<Inner, StoreError> {
    let lock_path = lock_path(path);
    let process_lock = ProcessLock::acquire(&lock_path)?;
    let mut connection = Connection::open(path).map_err(map_sql_error)?;
    connection
        .busy_timeout(Duration::ZERO)
        .map_err(map_sql_error)?;
    configure_database(&connection)?;
    migrate(&mut connection)?;
    recover(&mut connection)?;
    Ok(Inner {
        connection: Mutex::new(connection),
        _lock: Some(process_lock),
    })
}

#[cfg(test)]
fn open_unlocked_database_for_test(path: &Path) -> Result<Inner, StoreError> {
    let connection = Connection::open(path).map_err(map_sql_error)?;
    connection
        .busy_timeout(Duration::from_secs(2))
        .map_err(map_sql_error)?;
    configure_database(&connection)?;
    Ok(Inner {
        connection: Mutex::new(connection),
        _lock: None,
    })
}

fn configure_database(connection: &Connection) -> Result<(), StoreError> {
    connection
        .execute_batch("PRAGMA foreign_keys = ON;")
        .map_err(map_sql_error)?;
    let journal_mode: String = connection
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .map_err(map_sql_error)?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        return Err(StoreError::Unavailable);
    }
    connection
        .execute_batch("PRAGMA synchronous = FULL;")
        .map_err(map_sql_error)
}

fn lock_path(path: &Path) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(".lock");
    PathBuf::from(value)
}

fn migrate(connection: &mut Connection) -> Result<(), StoreError> {
    let has_migration_table: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
            [],
            |row| row.get(0),
        )
        .map_err(map_sql_error)?;
    let mut current = if has_migration_table {
        connection
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                [],
                |row| row.get(0),
            )
            .map_err(|_| StoreError::Migration)?
    } else {
        0
    };
    if current > SCHEMA_VERSION {
        return Err(StoreError::SchemaTooNew);
    }
    if current == 0 {
        run_with_busy_retry(connection, |connection| {
            let transaction = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_migration_error)?;
            transaction
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS schema_migrations (\n                        version INTEGER PRIMARY KEY,\n                        applied_at_ms INTEGER NOT NULL\n                    );",
                )
                .map_err(map_migration_error)?;
            transaction
                .execute_batch(INITIAL_MIGRATION)
                .map_err(map_migration_error)?;
            transaction
                .execute(
                    "INSERT INTO schema_migrations(version, applied_at_ms) VALUES (?1, ?2)",
                    params![1, crate::proto::now_ms() as i64],
                )
                .map_err(map_migration_error)?;
            transaction.commit().map_err(map_migration_error)
        })?;
        current = 1;
    }
    if current == 1 {
        run_with_busy_retry(connection, |connection| {
            let transaction = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_migration_error)?;
            transaction
                .execute_batch(GLOBAL_MAINTENANCE_INDEXES)
                .map_err(map_migration_error)?;
            transaction
                .execute(
                    "INSERT INTO schema_migrations(version, applied_at_ms) VALUES (?1, ?2)",
                    params![2, crate::proto::now_ms() as i64],
                )
                .map_err(map_migration_error)?;
            transaction.commit().map_err(map_migration_error)
        })?;
    }
    // Historical schemas never recorded signed provenance.
    if current <= 2 {
        run_with_busy_retry(connection, |connection| {
            let tx = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_migration_error)?;
            let populated: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM tenants) OR EXISTS(SELECT 1 FROM devices)
                      OR EXISTS(SELECT 1 FROM sessions) OR EXISTS(SELECT 1 FROM messages)
                      OR EXISTS(SELECT 1 FROM message_events)",
                    [],
                    |row| row.get(0),
                )
                .map_err(map_migration_error)?;
            if populated {
                return Err(StoreError::Migration);
            }
            tx.execute_batch(ORIGIN_SCOPED_MESSAGES)
                .map_err(map_migration_error)?;
            tx.execute(
                "INSERT INTO schema_migrations(version, applied_at_ms) VALUES (?1, ?2)",
                params![SCHEMA_VERSION, crate::proto::now_ms() as i64],
            )
            .map_err(map_migration_error)?;
            tx.commit().map_err(map_migration_error)
        })?;
    }
    Ok(())
}

fn recover(connection: &mut Connection) -> Result<(), StoreError> {
    run_with_busy_retry(connection, |connection| {
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(map_sql_error)?;
        transaction
            .execute(
                "UPDATE devices SET active_connection_id = NULL, active_nonce = NULL, online = 0, connected_at_ms = NULL",
                [],
            )
            .map_err(map_sql_error)?;
        transaction
            .execute("UPDATE sessions SET online = 0", [])
            .map_err(map_sql_error)?;
        transaction
            .execute(
                "UPDATE messages SET delivery_claim_generation = NULL, delivery_claim_nonce = NULL, delivery_written_at_ms = NULL",
                [],
            )
            .map_err(map_sql_error)?;
        transaction
            .execute(
                "UPDATE message_events SET receipt_claim_generation = NULL, receipt_claim_nonce = NULL",
                [],
            )
            .map_err(map_sql_error)?;
        transaction.commit().map_err(map_sql_error)
    })
}

fn map_migration_error(error: SqlError) -> StoreError {
    match map_sql_error(error) {
        StoreError::Busy => StoreError::Busy,
        _ => StoreError::Migration,
    }
}

fn map_sql_error(error: SqlError) -> StoreError {
    match error {
        SqlError::SqliteFailure(code, _) => match code.code {
            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => StoreError::Busy,
            ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => StoreError::Corrupt,
            ErrorCode::DiskFull
            | ErrorCode::CannotOpen
            | ErrorCode::ReadOnly
            | ErrorCode::SystemIoFailure => StoreError::Unavailable,
            _ => StoreError::Corrupt,
        },
        _ => StoreError::Corrupt,
    }
}

fn checked_i64(value: u64) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::InvalidInput)
}

fn sqlite_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

fn validate_text(value: &str) -> Result<(), StoreError> {
    if value.is_empty() || value.len() > 4096 || value.contains('\0') {
        Err(StoreError::InvalidInput)
    } else {
        Ok(())
    }
}

fn verify_lease(transaction: &Transaction<'_>, lease: &ConnectionLease) -> Result<(), StoreError> {
    let found: Option<i64> = transaction
        .query_row(
            "SELECT 1 FROM devices\n             WHERE tenant_id = ?1 AND device_id = ?2 AND online = 1\n               AND active_generation = ?3 AND active_nonce = ?4",
            params![
                lease.tenant_id,
                lease.device_id,
                checked_i64(lease.generation)?,
                lease.nonce.as_slice()
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sql_error)?;
    if found.is_some() {
        Ok(())
    } else {
        Err(StoreError::StaleConnection)
    }
}

fn mark_expired(
    transaction: &Transaction<'_>,
    tenant_id: &str,
    message_id: &str,
    origin: &str,
    now: i64,
) -> Result<bool, StoreError> {
    let changed = transaction
        .execute(
            concat!(
                "UPDATE messages SET status = ?4, updated_at_ms = ?3,\n               delivery_claim_generation = NULL, delivery_claim_nonce = NULL, delivery_written_at_ms = NULL\n             WHERE tenant_id = ?1 AND message_id = ?2 AND expires_at_ms <= ?3 AND origin_device_id = ?5\n               AND status IN ",
                undelivered_statuses!(),
            ),
            params![tenant_id, message_id, now, MessageStatus::Expired.as_str(), origin],
        )
        .map_err(map_sql_error)?;
    if changed == 0 {
        return Ok(false);
    }
    transaction
        .execute(
            "INSERT INTO message_events(tenant_id, message_id, status, actor_device_id, detail_json, at_ms, origin_device_id)\n             VALUES (?1, ?2, ?4, NULL, '{}', ?3, ?5)",
            params![tenant_id, message_id, now, MessageStatus::Expired.as_str(), origin],
        )
        .map_err(map_sql_error)?;
    Ok(true)
}

fn expire_due(transaction: &Transaction<'_>, now: i64) -> Result<usize, StoreError> {
    let mut due = Vec::new();
    {
        let mut statement = transaction.prepare(EXPIRY_SQL).map_err(map_sql_error)?;
        let rows = statement
            .query_map(params![now, MAINTENANCE_BATCH_SIZE], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(map_sql_error)?;
        for row in rows {
            due.push(row.map_err(map_sql_error)?);
        }
    }
    let mut expired = 0;
    for (tenant_id, message_id, origin) in &due {
        expired += usize::from(mark_expired(
            transaction,
            tenant_id,
            message_id,
            origin,
            now,
        )?);
    }
    Ok(expired)
}

fn receipt_token(
    lease: &ConnectionLease,
    message_id: String,
    event_id: i64,
    status: MessageStatus,
) -> OutboundToken {
    OutboundToken {
        kind: TokenKind::Receipt,
        tenant_id: lease.tenant_id.clone(),
        origin_device_id: lease.device_id.clone(),
        message_id,
        event_id: Some(event_id),
        event_status: Some(status),
        generation: lease.generation,
        nonce: lease.nonce,
    }
}

fn delivery_token(
    lease: &ConnectionLease,
    message_id: String,
    origin_device_id: DeviceId,
) -> OutboundToken {
    OutboundToken {
        kind: TokenKind::Delivery,
        tenant_id: lease.tenant_id.clone(),
        origin_device_id,
        message_id,
        event_id: None,
        event_status: None,
        generation: lease.generation,
        nonce: lease.nonce,
    }
}

#[allow(async_fn_in_trait)]
impl Store for SqliteStore {
    async fn connect(
        &self,
        device: AuthenticatedDevice,
        connection_id: ConnectionId,
    ) -> Result<ConnectionLease, StoreError> {
        validate_text(&device.tenant_id)?;
        validate_text(&device.device_id)?;
        validate_text(&connection_id.0)?;
        let now = checked_i64(self.clock.now_ms())?;
        let not_after = checked_i64(device.credential_not_after_ms)?;
        if now >= not_after {
            return Err(StoreError::CredentialExpired);
        }
        self.run(move |connection| {
            let transaction = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_sql_error)?;
            transaction
                .execute(
                    "INSERT INTO tenants(id, created_at_ms) VALUES (?1, ?2) ON CONFLICT (id) DO NOTHING",
                    params![device.tenant_id, now],
                )
                .map_err(map_sql_error)?;
            transaction
                .execute(
                    "INSERT INTO devices(tenant_id, device_id, credential_not_after_ms, online, last_seen_at_ms)\n                     VALUES (?1, ?2, ?3, 0, ?4) ON CONFLICT (tenant_id, device_id) DO NOTHING",
                    params![device.tenant_id, device.device_id, not_after, now],
                )
                .map_err(map_sql_error)?;
            let prior_generation: i64 = transaction
                .query_row(
                    "SELECT active_generation FROM devices WHERE tenant_id = ?1 AND device_id = ?2",
                    params![device.tenant_id, device.device_id],
                    |row| row.get(0),
                )
                .map_err(map_sql_error)?;
            let generation = prior_generation.checked_add(1).ok_or(StoreError::Corrupt)?;
            let nonce = *uuid::Uuid::new_v4().as_bytes();
            transaction
                .execute(
                    "UPDATE sessions SET online = 0 WHERE tenant_id = ?1 AND owner_device_id = ?2",
                    params![device.tenant_id, device.device_id],
                )
                .map_err(map_sql_error)?;
            transaction
                .execute(
                    "UPDATE messages SET delivery_claim_generation = NULL, delivery_claim_nonce = NULL, delivery_written_at_ms = NULL\n                     WHERE tenant_id = ?1 AND to_device_id = ?2",
                    params![device.tenant_id, device.device_id],
                )
                .map_err(map_sql_error)?;
            transaction
                .execute(
                    "UPDATE message_events SET receipt_claim_generation = NULL, receipt_claim_nonce = NULL\n                     WHERE tenant_id = ?1 AND origin_device_id = ?2",
                    params![device.tenant_id, device.device_id],
                )
                .map_err(map_sql_error)?;
            transaction
                .execute(
                    "UPDATE devices SET active_connection_id = ?3, active_generation = ?4, active_nonce = ?5,\n                         credential_not_after_ms = ?6, online = 1, connected_at_ms = ?7, last_seen_at_ms = ?7\n                     WHERE tenant_id = ?1 AND device_id = ?2",
                    params![
                        device.tenant_id,
                        device.device_id,
                        connection_id.0,
                        generation,
                        nonce.as_slice(),
                        not_after,
                        now
                    ],
                )
                .map_err(map_sql_error)?;
            transaction.commit().map_err(map_sql_error)?;
            Ok(ConnectionLease {
                tenant_id: device.tenant_id.clone(),
                device_id: device.device_id.clone(),
                generation: generation as u64,
                nonce,
            })
        })
        .await
    }

    async fn disconnect(&self, connection: &ConnectionLease) -> Result<(), StoreError> {
        let lease = connection.clone();
        let now = checked_i64(self.clock.now_ms())?;
        self.run(move |database| {
            let transaction = database
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_sql_error)?;
            verify_lease(&transaction, &lease)?;
            transaction
                .execute(
                    "UPDATE sessions SET online = 0, last_seen_at_ms = ?3\n                     WHERE tenant_id = ?1 AND owner_device_id = ?2",
                    params![lease.tenant_id, lease.device_id, now],
                )
                .map_err(map_sql_error)?;
            transaction
                .execute(
                    "UPDATE messages SET delivery_claim_generation = NULL, delivery_claim_nonce = NULL, delivery_written_at_ms = NULL\n                     WHERE tenant_id = ?1 AND to_device_id = ?2 AND delivery_claim_generation = ?3 AND delivery_claim_nonce = ?4",
                    params![lease.tenant_id, lease.device_id, checked_i64(lease.generation)?, lease.nonce.as_slice()],
                )
                .map_err(map_sql_error)?;
            transaction
                .execute(
                    "UPDATE message_events SET receipt_claim_generation = NULL, receipt_claim_nonce = NULL\n                     WHERE tenant_id = ?1 AND receipt_claim_generation = ?3 AND receipt_claim_nonce = ?4\n                       AND origin_device_id = ?2",
                    params![lease.tenant_id, lease.device_id, checked_i64(lease.generation)?, lease.nonce.as_slice()],
                )
                .map_err(map_sql_error)?;
            transaction
                .execute(
                    "UPDATE devices SET active_connection_id = NULL, active_nonce = NULL, online = 0, connected_at_ms = NULL, last_seen_at_ms = ?3\n                     WHERE tenant_id = ?1 AND device_id = ?2",
                    params![lease.tenant_id, lease.device_id, now],
                )
                .map_err(map_sql_error)?;
            transaction.commit().map_err(map_sql_error)
        })
        .await
    }

    async fn replace_sessions(
        &self,
        connection: &ConnectionLease,
        sessions: Vec<SessionAdvertisement>,
    ) -> Result<SnapshotResult, StoreError> {
        let mut bytes = 0usize;
        let mut unique = HashSet::new();
        for session in &sessions {
            validate_text(&session.id)?;
            validate_text(&session.harness)?;
            if !unique.insert(session.id.clone()) {
                return Err(StoreError::InvalidInput);
            }
            bytes = bytes
                .checked_add(session.id.len())
                .and_then(|n| n.checked_add(session.harness.len()))
                .and_then(|n| n.checked_add(session.metadata_json.len()))
                .and_then(|n| n.checked_add(session.name.as_ref().map_or(0, String::len)))
                .ok_or(StoreError::InvalidInput)?;
        }
        if bytes > self.policy.max_snapshot_bytes {
            return Err(StoreError::InvalidInput);
        }
        let lease = connection.clone();
        let now = checked_i64(self.clock.now_ms())?;
        self.run(move |database| {
            let transaction = database
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_sql_error)?;
            verify_lease(&transaction, &lease)?;
            let advertised: HashSet<&str> = sessions.iter().map(|item| item.id.as_str()).collect();
            let mut owned = Vec::new();
            {
                let mut statement = transaction
                    .prepare("SELECT session_id FROM sessions WHERE tenant_id = ?1 AND owner_device_id = ?2")
                    .map_err(map_sql_error)?;
                let rows = statement
                    .query_map(params![lease.tenant_id, lease.device_id], |row| row.get::<_, String>(0))
                    .map_err(map_sql_error)?;
                for row in rows {
                    owned.push(row.map_err(map_sql_error)?);
                }
            }
            for omitted in owned.iter().filter(|id| !advertised.contains(id.as_str())) {
                transaction
                    .execute(
                        "UPDATE messages SET delivery_claim_generation = NULL, delivery_claim_nonce = NULL, delivery_written_at_ms = NULL\n                         WHERE tenant_id = ?1 AND to_session_id = ?2",
                        params![lease.tenant_id, omitted],
                    )
                    .map_err(map_sql_error)?;
            }
            transaction
                .execute(
                    "UPDATE sessions SET online = 0, last_seen_at_ms = ?3 WHERE tenant_id = ?1 AND owner_device_id = ?2",
                    params![lease.tenant_id, lease.device_id, now],
                )
                .map_err(map_sql_error)?;
            let mut result = SnapshotResult::default();
            for session in &sessions {
                let owner: Option<String> = transaction
                    .query_row(
                        "SELECT owner_device_id FROM sessions WHERE tenant_id = ?1 AND session_id = ?2",
                        params![lease.tenant_id, session.id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(map_sql_error)?;
                if owner.as_deref().is_some_and(|owner| owner != lease.device_id) {
                    result.conflicts.push(session.id.clone());
                    continue;
                }
                transaction
                    .execute(
                        "INSERT INTO sessions(tenant_id, session_id, owner_device_id, name, harness, metadata_json, online, last_seen_at_ms)\n                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7)\n                         ON CONFLICT(tenant_id, session_id) DO UPDATE SET\n                           name = excluded.name, harness = excluded.harness, metadata_json = excluded.metadata_json,\n                           online = 1, last_seen_at_ms = excluded.last_seen_at_ms\n                         WHERE sessions.owner_device_id = excluded.owner_device_id",
                        params![lease.tenant_id, session.id, lease.device_id, session.name, session.harness, session.metadata_json, now],
                    )
                    .map_err(map_sql_error)?;
                result.applied.push(session.id.clone());
            }
            result.applied.sort();
            result.conflicts.sort();
            transaction.commit().map_err(map_sql_error)?;
            Ok(result)
        })
        .await
    }

    async fn list_sessions(
        &self,
        connection: &ConnectionLease,
    ) -> Result<Vec<DirectoryEntry>, StoreError> {
        let lease = connection.clone();
        self.run(move |database| {
            let transaction = database
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_sql_error)?;
            verify_lease(&transaction, &lease)?;
            let result = {
                let mut statement = transaction
                    .prepare(
                        "SELECT session_id, owner_device_id, name, harness, metadata_json\n                         FROM sessions WHERE tenant_id = ?1 AND online = 1 ORDER BY session_id",
                    )
                    .map_err(map_sql_error)?;
                let rows = statement
                    .query_map(params![lease.tenant_id], |row| {
                        Ok(DirectoryEntry {
                            id: row.get(0)?,
                            owner_device_id: row.get(1)?,
                            name: row.get(2)?,
                            harness: row.get(3)?,
                            metadata_json: row.get(4)?,
                        })
                    })
                    .map_err(map_sql_error)?;
                let mut result = Vec::new();
                for row in rows {
                    result.push(row.map_err(map_sql_error)?);
                }
                result
            };
            transaction.commit().map_err(map_sql_error)?;
            Ok(result)
        })
        .await
    }

    async fn submit(
        &self,
        connection: &ConnectionLease,
        message: NewMessage,
    ) -> Result<SubmitOutcome, StoreError> {
        validate_text(&message.id)?;
        validate_text(&message.to_session)?;
        validate_text(&message.from_mode)?;
        if let Some(value) = &message.from_session {
            validate_text(value)?;
        }
        if let Some(value) = &message.reply_to {
            validate_text(value)?;
        }
        if message.payload.len() > self.policy.max_payload_bytes {
            return Err(StoreError::InvalidInput);
        }
        let lease = connection.clone();
        let now = checked_i64(self.clock.now_ms())?;
        let ttl_ms = checked_i64(self.policy.queue_ttl.as_millis() as u64)?;
        let cap =
            i64::try_from(self.policy.per_session_cap).map_err(|_| StoreError::InvalidInput)?;
        self.run(move |database| {
            let transaction = database
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_sql_error)?;
            verify_lease(&transaction, &lease)?;
            expire_due(&transaction, now)?;
            mark_expired(&transaction, &lease.tenant_id, &message.id, &lease.device_id, now)?;

            type Existing = (
                String,
                String,
                Option<String>,
                Option<String>,
                String,
                Vec<u8>,
                String,
            );
            let existing: Option<Existing> = transaction
                .query_row(
                    "SELECT origin_device_id, to_session_id, from_session, reply_to, from_mode, payload, status\n                     FROM messages WHERE tenant_id = ?1 AND message_id = ?2 AND origin_device_id = ?3",
                    params![lease.tenant_id, message.id, lease.device_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
                )
                .optional()
                .map_err(map_sql_error)?;
            if let Some((origin, to_session, from_session, reply_to, from_mode, payload, status)) = existing {
                if origin != lease.device_id
                    || to_session != message.to_session
                    || from_session != message.from_session
                    || reply_to != message.reply_to
                    || from_mode != message.from_mode
                    || payload != message.payload
                {
                    return Err(StoreError::MessageConflict);
                }
                let status = MessageStatus::parse(&status)?;
                // Dedup reports current state, not a write of any event.
                transaction.commit().map_err(map_sql_error)?;
                return Ok(SubmitOutcome {
                    message_id: message.id.clone(),
                    status,
                    deduplicated: true,
                    initial_receipt_token: None,
                });
            }

            if let Some(from_session) = &message.from_session {
                let owner: Option<String> = transaction
                    .query_row(
                        "SELECT owner_device_id FROM sessions WHERE tenant_id = ?1 AND session_id = ?2",
                        params![lease.tenant_id, from_session],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(map_sql_error)?;
                if owner.as_deref() != Some(lease.device_id.as_str()) {
                    return Err(StoreError::NotFound);
                }
            }
            let target: Option<(String, i64)> = transaction
                .query_row(
                    "SELECT owner_device_id, online FROM sessions WHERE tenant_id = ?1 AND session_id = ?2",
                    params![lease.tenant_id, message.to_session],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(map_sql_error)?;
            let (to_device_id, target_online) = target.ok_or(StoreError::NotFound)?;
            let count: i64 = transaction
                .query_row(
                    SESSION_BACKLOG_SQL,
                    params![lease.tenant_id, message.to_session, now],
                    |row| row.get(0),
                )
                .map_err(map_sql_error)?;
            if count >= cap {
                return Err(StoreError::Capacity);
            }
            let sender_not_after: i64 = transaction
                .query_row(
                    "SELECT credential_not_after_ms FROM devices WHERE tenant_id = ?1 AND device_id = ?2",
                    params![lease.tenant_id, lease.device_id],
                    |row| row.get(0),
                )
                .map_err(map_sql_error)?;
            let expires_at = now.checked_add(ttl_ms).ok_or(StoreError::InvalidInput)?.min(sender_not_after);
            if now >= expires_at {
                return Err(StoreError::CredentialExpired);
            }
            let backlog: i64 = transaction
                .query_row(
                    SESSION_BACKLOG_SQL,
                    params![lease.tenant_id, message.to_session, now],
                    |row| row.get(0),
                )
                .map_err(map_sql_error)?;
            let status = if target_online != 0 && backlog == 0 {
                MessageStatus::Accepted
            } else {
                MessageStatus::Queued
            };
            transaction
                .execute(
                    "INSERT INTO messages(tenant_id, message_id, origin_device_id, to_session_id, to_device_id,\n                       from_session, reply_to, from_mode, payload, status, sender_not_after_ms, created_at_ms, updated_at_ms, expires_at_ms)\n                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12, ?13)",
                    params![lease.tenant_id, message.id, lease.device_id, message.to_session, to_device_id,
                        message.from_session, message.reply_to, message.from_mode, message.payload,
                        status.as_str(), sender_not_after, now, expires_at],
                )
                .map_err(map_sql_error)?;
            transaction
                .execute(
                    "INSERT INTO message_events(tenant_id, message_id, status, actor_device_id, detail_json, at_ms, origin_device_id,\n                       receipt_claim_generation, receipt_claim_nonce) VALUES (?1, ?2, ?3, ?4, '{}', ?5, ?4, ?6, ?7)",
                    params![lease.tenant_id, message.id, status.as_str(), lease.device_id, now,
                        checked_i64(lease.generation)?, lease.nonce.as_slice()],
                )
                .map_err(map_sql_error)?;
            let event_id = transaction.last_insert_rowid();
            transaction.commit().map_err(map_sql_error)?;
            Ok(SubmitOutcome {
                message_id: message.id.clone(),
                status,
                deduplicated: false,
                initial_receipt_token: Some(receipt_token(&lease, message.id.clone(), event_id, status)),
            })
        })
        .await
    }

    async fn claim_outbound(
        &self,
        connection: &ConnectionLease,
        limit: usize,
    ) -> Result<Vec<Outbound>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let lease = connection.clone();
        let now = checked_i64(self.clock.now_ms())?;
        self.run(move |database| {
            let transaction = database
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_sql_error)?;
            verify_lease(&transaction, &lease)?;
            expire_due(&transaction, now)?;
            type Candidate = (String, String, Option<String>, Option<String>, String, Vec<u8>, String, String);
            let mut candidates: Vec<Candidate> = Vec::new();
            {
                let mut statement = transaction
                    .prepare(
                        concat!(
                            "SELECT messages.message_id, messages.to_session_id, messages.from_session, messages.reply_to,\n                                messages.from_mode, messages.payload, messages.status, messages.origin_device_id\n                         FROM messages JOIN sessions\n                           ON sessions.tenant_id = messages.tenant_id AND sessions.session_id = messages.to_session_id\n                         WHERE messages.tenant_id = ?1 AND messages.to_device_id = ?2\n                           AND sessions.owner_device_id = ?2 AND sessions.online = 1\n                           AND messages.status IN ",
                            undelivered_statuses!(),
                            " AND messages.expires_at_ms > ?3\n                           AND messages.delivery_claim_generation IS NULL\n                         ORDER BY messages.created_at_ms, messages.message_id, messages.origin_device_id LIMIT ?4",
                        ),
                    )
                    .map_err(map_sql_error)?;
                let rows = statement
                    .query_map(params![lease.tenant_id, lease.device_id, now, sqlite_limit(limit)], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?))
                    })
                    .map_err(map_sql_error)?;
                for row in rows {
                    candidates.push(row.map_err(map_sql_error)?);
                }
            }
            let mut outbound = Vec::new();
            for (message_id, to_session, from_session, reply_to, from_mode, payload, status_text, origin_device_id) in candidates {
                if outbound.len() >= limit {
                    break;
                }
                let blocked: i64 = transaction
                    .query_row(
                        concat!(
                            "SELECT COUNT(*) FROM messages earlier JOIN messages current\n                           ON current.tenant_id = earlier.tenant_id AND current.message_id = ?2 AND current.origin_device_id = ?6\n                         WHERE earlier.tenant_id = ?1 AND earlier.to_session_id = current.to_session_id\n                           AND earlier.status IN ",
                            undelivered_statuses!(),
                            " AND earlier.expires_at_ms > ?5\n                           AND ((earlier.created_at_ms, earlier.message_id, earlier.origin_device_id) <\n                             (current.created_at_ms, current.message_id, current.origin_device_id))\n                           AND (earlier.delivery_claim_generation IS NULL OR earlier.delivery_claim_nonce IS NULL\n                             OR earlier.delivery_claim_generation != ?3 OR earlier.delivery_claim_nonce != ?4)",
                        ),
                        params![lease.tenant_id, message_id, checked_i64(lease.generation)?, lease.nonce.as_slice(), now, origin_device_id],
                        |row| row.get(0),
                    )
                    .map_err(map_sql_error)?;
                if blocked != 0 {
                    continue;
                }
                let status = MessageStatus::parse(&status_text)?;
                if status == MessageStatus::Queued {
                    transaction
                        .execute(
                            "UPDATE messages SET status = ?4, updated_at_ms = ?3 WHERE tenant_id = ?1 AND message_id = ?2 AND origin_device_id = ?5",
                            params![lease.tenant_id, message_id, now, MessageStatus::Accepted.as_str(), origin_device_id],
                        )
                        .map_err(map_sql_error)?;
                    transaction
                        .execute(
                            "INSERT INTO message_events(tenant_id, message_id, status, actor_device_id, detail_json, at_ms, origin_device_id)\n                             VALUES (?1, ?2, ?4, NULL, '{}', ?3, ?5)",
                            params![lease.tenant_id, message_id, now, MessageStatus::Accepted.as_str(), origin_device_id],
                        )
                        .map_err(map_sql_error)?;
                }
                let changed = transaction
                    .execute(
                        "UPDATE messages SET delivery_claim_generation = ?3, delivery_claim_nonce = ?4, attempts = attempts + 1\n                         WHERE tenant_id = ?1 AND message_id = ?2 AND delivery_claim_generation IS NULL AND origin_device_id = ?6\n                           AND EXISTS (SELECT 1 FROM sessions WHERE sessions.tenant_id = messages.tenant_id\n                             AND sessions.session_id = messages.to_session_id\n                             AND sessions.owner_device_id = ?5 AND sessions.online = 1)",
                        params![lease.tenant_id, message_id, checked_i64(lease.generation)?, lease.nonce.as_slice(), lease.device_id, origin_device_id],
                    )
                    .map_err(map_sql_error)?;
                if changed == 1 {
                    let token = delivery_token(&lease, message_id.clone(), origin_device_id.clone());
                    outbound.push(Outbound::Delivery(DeliveryAttempt {
                        message_id,
                        origin_device_id,
                        to_session,
                        from_session,
                        reply_to,
                        from_mode,
                        payload,
                        token,
                    }));
                }
            }
            if outbound.len() < limit {
                let remaining = limit - outbound.len();
                let mut receipts = Vec::new();
                {
                    let mut statement = transaction
                        .prepare(
                            concat!(
                                "SELECT events.id, events.message_id, events.status, events.recipient_proof,
                                    messages.to_device_id, messages.to_session_id,
                                    CASE WHEN events.recipient_proof IS NOT NULL THEN messages.payload END\n                             FROM message_events events JOIN messages\n                               ON messages.tenant_id = events.tenant_id AND messages.message_id = events.message_id AND messages.origin_device_id = events.origin_device_id\n                             WHERE events.tenant_id = ?1 AND messages.origin_device_id = ?2\n                               AND NOT (messages.status IN ",
                                undelivered_statuses!(),
                                " AND messages.expires_at_ms <= ?4)\n                               AND events.id > messages.receipt_cursor_event_id\n                               AND events.receipt_claim_generation IS NULL\n                               AND events.id = (SELECT MIN(next.id) FROM message_events next\n                                 WHERE next.tenant_id = events.tenant_id AND next.message_id = events.message_id AND next.origin_device_id = events.origin_device_id\n                                   AND next.id > messages.receipt_cursor_event_id)\n                             ORDER BY events.id LIMIT ?3",
                            ),
                        )
                        .map_err(map_sql_error)?;
                    let rows = statement
                        .query_map(params![lease.tenant_id, lease.device_id, sqlite_limit(remaining), now], |row| {
                            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
                                row.get::<_, Option<Vec<u8>>>(3)?, row.get::<_, String>(4)?, row.get::<_, String>(5)?,
                                row.get::<_, Option<Vec<u8>>>(6)?))
                        })
                        .map_err(map_sql_error)?;
                    for row in rows {
                        receipts.push(row.map_err(map_sql_error)?);
                    }
                }
                for (event_id, message_id, status, signed_bytes, recipient_device_id, to_session, payload) in receipts {
                    let status = MessageStatus::parse(&status)?;
                    let proof = match (signed_bytes, payload) {
                        (Some(signed_bytes), Some(payload)) => Some(RecipientProof {
                            tenant_id: lease.tenant_id.clone(),
                            message_id: message_id.clone(),
                            origin_device_id: lease.device_id.clone(),
                            recipient_device_id,
                            to_session,
                            status,
                            envelope_commitment: Sha256::digest(&payload).into(),
                            signed_bytes,
                        }),
                        (None, None) if !status.requires_recipient_proof() => None,
                        _ => return Err(StoreError::Corrupt),
                    };
                    let changed = transaction
                        .execute(
                            "UPDATE message_events SET receipt_claim_generation = ?4, receipt_claim_nonce = ?5\n                             WHERE tenant_id = ?1 AND message_id = ?2 AND id = ?3 AND receipt_claim_generation IS NULL AND origin_device_id = ?6",
                            params![lease.tenant_id, message_id, event_id, checked_i64(lease.generation)?, lease.nonce.as_slice(), lease.device_id],
                        )
                        .map_err(map_sql_error)?;
                    if changed == 1 {
                        outbound.push(Outbound::Receipt(ReceiptAttempt {
                            message_id: message_id.clone(),
                            status,
                            proof,
                            token: receipt_token(&lease, message_id, event_id, status),
                        }));
                    }
                }
            }
            transaction.commit().map_err(map_sql_error)?;
            Ok(outbound)
        })
        .await
    }

    async fn confirm_outbound(
        &self,
        connection: &ConnectionLease,
        token: OutboundToken,
    ) -> Result<(), StoreError> {
        let lease = connection.clone();
        if token.tenant_id != lease.tenant_id
            || token.generation != lease.generation
            || token.nonce != lease.nonce
        {
            return Err(StoreError::StaleConnection);
        }
        let now = checked_i64(self.clock.now_ms())?;
        self.run(move |database| {
            let transaction = database
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_sql_error)?;
            verify_lease(&transaction, &lease)?;
            match token.kind {
                TokenKind::Delivery => {
                    transaction
                        .execute(
                            "UPDATE messages SET delivery_written_at_ms = ?3\n                             WHERE tenant_id = ?1 AND message_id = ?2\n                               AND delivery_claim_generation = ?4 AND delivery_claim_nonce = ?5 AND origin_device_id = ?6 AND to_device_id = ?7",
                            params![lease.tenant_id, token.message_id, now, checked_i64(lease.generation)?, lease.nonce.as_slice(), token.origin_device_id, lease.device_id],
                        )
                        .map_err(map_sql_error)?;
                }
                TokenKind::Receipt => {
                    let event_id = token.event_id.ok_or(StoreError::InvalidInput)?;
                    let event_status = token.event_status.ok_or(StoreError::InvalidInput)?;
                    let cursor: Option<i64> = transaction
                        .query_row(
                            "SELECT receipt_cursor_event_id FROM messages\n                             WHERE tenant_id = ?1 AND message_id = ?2 AND origin_device_id = ?3",
                            params![lease.tenant_id, token.message_id, lease.device_id],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(map_sql_error)?;
                    let cursor = cursor.ok_or(StoreError::NotFound)?;
                    if cursor < event_id {
                        let next: i64 = transaction
                            .query_row(
                                "SELECT id FROM message_events WHERE tenant_id = ?1 AND message_id = ?2 AND id > ?3 AND origin_device_id = ?4 ORDER BY id LIMIT 1",
                                params![lease.tenant_id, token.message_id, cursor, lease.device_id],
                                |row| row.get(0),
                            )
                            .map_err(map_sql_error)?;
                        if next != event_id {
                            return Err(StoreError::InvalidTransition);
                        }
                        let claimed: Option<i64> = transaction
                            .query_row(
                                "SELECT 1 FROM message_events WHERE tenant_id = ?1 AND message_id = ?2 AND id = ?3\n                                   AND receipt_claim_generation = ?4 AND receipt_claim_nonce = ?5 AND status = ?6 AND origin_device_id = ?7",
                                params![lease.tenant_id, token.message_id, event_id, checked_i64(lease.generation)?, lease.nonce.as_slice(), event_status.as_str(), lease.device_id],
                                |row| row.get(0),
                            )
                            .optional()
                            .map_err(map_sql_error)?;
                        if claimed.is_none() {
                            return Err(StoreError::InvalidTransition);
                        }
                        transaction
                            .execute(
                                "UPDATE messages SET receipt_cursor_event_id = ?3 WHERE tenant_id = ?1 AND message_id = ?2 AND origin_device_id = ?4",
                                params![lease.tenant_id, token.message_id, event_id, lease.device_id],
                            )
                            .map_err(map_sql_error)?;
                        transaction
                            .execute(
                                "UPDATE message_events SET receipt_claim_generation = NULL, receipt_claim_nonce = NULL\n                                 WHERE tenant_id = ?1 AND message_id = ?2 AND id = ?3 AND origin_device_id = ?4",
                                params![lease.tenant_id, token.message_id, event_id, lease.device_id],
                            )
                            .map_err(map_sql_error)?;
                    }
                }
            }
            transaction.commit().map_err(map_sql_error)
        })
        .await
    }

    async fn acknowledge(
        &self,
        connection: &ConnectionLease,
        receipt: DeliveryReceipt,
    ) -> Result<(), StoreError> {
        let lease = connection.clone();
        let clock = self.clock.clone();
        let max_proof_bytes = self.policy.max_payload_bytes;
        self.run(move |database| {
            let transaction = database
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_sql_error)?;
            verify_lease(&transaction, &lease)?;
            let now = checked_i64(clock.now_ms())?;
            let proof = &receipt.proof;
            // The verified signed origin only selects a candidate. The stored row
            // and recipient role determine authority, never a request routing field.
            type ReceiptRow = (String, String, Vec<u8>);
            let current: Option<ReceiptRow> = transaction
                .query_row(
                    "SELECT to_device_id, to_session_id, payload FROM messages
                     WHERE tenant_id = ?1 AND message_id = ?2 AND origin_device_id = ?3 AND to_device_id = ?4",
                    params![lease.tenant_id, proof.message_id, proof.origin_device_id, lease.device_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(map_sql_error)?;
            let (target_device, target_session, payload) = current.ok_or(StoreError::NotFound)?;
            if receipt.lease != lease {
                return Err(StoreError::StaleConnection);
            }
            if proof.tenant_id != lease.tenant_id || proof.recipient_device_id != target_device
                || proof.to_session != target_session || proof.signed_bytes.is_empty()
                || proof.signed_bytes.len() > max_proof_bytes
                || proof.envelope_commitment != <[u8; 32]>::from(Sha256::digest(&payload))
            {
                return Err(StoreError::InvalidInput);
            }
            if !proof.status.requires_recipient_proof() {
                return Err(StoreError::InvalidTransition);
            }
            expire_due(&transaction, now)?;
            let current = if mark_expired(&transaction, &lease.tenant_id, &proof.message_id, &proof.origin_device_id, now)? {
                MessageStatus::Expired
            } else {
                // expire_due may have just transitioned this row in its batch.
                let status = transaction.query_row(
                    "SELECT status FROM messages WHERE tenant_id = ?1 AND message_id = ?2 AND origin_device_id = ?3",
                    params![lease.tenant_id, proof.message_id, proof.origin_device_id],
                    |row| row.get::<_, String>(0),
                ).map_err(map_sql_error)?;
                MessageStatus::parse(&status)?
            };
            if current == proof.status {
                transaction.commit().map_err(map_sql_error)?;
                return Ok(());
            }
            if !current.permits(proof.status) {
                return Err(StoreError::InvalidTransition);
            }
            transaction.execute(
                "UPDATE messages SET status = ?3, updated_at_ms = ?4,
                       delivery_claim_generation = NULL, delivery_claim_nonce = NULL, delivery_written_at_ms = NULL
                 WHERE tenant_id = ?1 AND message_id = ?2 AND origin_device_id = ?5",
                params![lease.tenant_id, proof.message_id, proof.status.as_str(), now, proof.origin_device_id],
            ).map_err(map_sql_error)?;
            transaction.execute(
                "INSERT INTO message_events(tenant_id, message_id, status, actor_device_id, detail_json, at_ms, origin_device_id, recipient_proof)
                 VALUES (?1, ?2, ?3, ?4, '{}', ?5, ?6, ?7)",
                params![lease.tenant_id, proof.message_id, proof.status.as_str(), lease.device_id, now, proof.origin_device_id, proof.signed_bytes],
            ).map_err(map_sql_error)?;
            transaction.commit().map_err(map_sql_error)
        })
        .await
    }

    async fn maintain(&self) -> Result<MaintenanceResult, StoreError> {
        let now = checked_i64(self.clock.now_ms())?;
        let retention = checked_i64(self.policy.terminal_retention.as_millis() as u64)?;
        self.run(move |database| {
            let transaction = database
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_sql_error)?;
            let expired = expire_due(&transaction, now)?;
            let cutoff = now.saturating_sub(retention);
            let collected = transaction
                .execute(GC_SQL, params![cutoff, MAINTENANCE_BATCH_SIZE])
                .map_err(map_sql_error)?;
            transaction.commit().map_err(map_sql_error)?;
            Ok(MaintenanceResult { expired, collected })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_store_rejects_database_that_cannot_enter_wal_mode() {
        // SQLite accepts the PRAGMA on an in-memory database but returns "memory", not "wal".
        let connection = Connection::open_in_memory().unwrap();
        assert_eq!(
            configure_database(&connection),
            Err(StoreError::Unavailable)
        );
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn sqlite_limit_saturates_without_wrapping_to_a_negative_limit() {
        assert_eq!(sqlite_limit(usize::MAX), i64::MAX);
    }
}
