use super::*;
use crate::clock::Clock;
use crate::intercom::prekey::{CLOCK_SKEW_MS, QUEUE_TTL_MS};
use rusqlite::{params, Connection, Error as SqlError, ErrorCode, OptionalExtension, Transaction};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(in crate::relay) mod endpoints;

const SCHEMA_VERSION: i64 = 7;
const CANDIDATE_SEEK_INDEXES: &str = include_str!("migrations/007_candidate_seek_indexes.sql");
const ENDPOINT_UNKNOWN: &str = include_str!("migrations/006_endpoint_unknown.sql");
const STORE_HARDENING: &str = include_str!("migrations/005_store_hardening.sql");
const ENDPOINTS: &str = include_str!("migrations/004_endpoint_inbox.sql");
const ORIGIN_SCOPED_MESSAGES: &str = include_str!("migrations/003_origin_scoped_messages.sql");
const INITIAL_MIGRATION: &str = include_str!("migrations/001_initial.sql");
const GLOBAL_MAINTENANCE_INDEXES: &str =
    include_str!("migrations/002_global_maintenance_indexes.sql");
const BUSY_BACKOFFS_MS: [u64; 7] = [1, 2, 4, 8, 16, 32, 64];
const MAINTENANCE_BATCH_SIZE: i64 = 64;

fn open_private_file(path: &Path) -> Result<File, StoreError> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        let file = options.open(path).map_err(|_| StoreError::Unavailable)?;
        if !file
            .metadata()
            .map_err(|_| StoreError::Unavailable)?
            .is_file()
        {
            return Err(StoreError::Unavailable);
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|_| StoreError::Unavailable)?;
        Ok(file)
    }
    #[cfg(not(unix))]
    options.open(path).map_err(|_| StoreError::Unavailable)
}

#[cfg(unix)]
fn database_sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut sidecar = path.as_os_str().to_os_string();
    sidecar.push(suffix);
    PathBuf::from(sidecar)
}

/// Makes the WAL and shared-memory files private, and returns the
/// descriptors it did that through. SQLite marks a WAL database as in use
/// with a POSIX lock on the `-shm` file, and a process loses such a lock
/// when it closes any descriptor of the locked file: descriptors opened
/// while a connection is open must be closed after it.
#[cfg(unix)]
fn harden_database_sidecars(path: &Path) -> Result<Vec<File>, StoreError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut hardened = Vec::new();
    for suffix in ["-wal", "-shm"] {
        let sidecar = database_sidecar_path(path, suffix);
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW);
        let file = match options.open(&sidecar) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(StoreError::Unavailable),
        };
        if !file
            .metadata()
            .map_err(|_| StoreError::Unavailable)?
            .is_file()
        {
            return Err(StoreError::Unavailable);
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|_| StoreError::Unavailable)?;
        hardened.push(file);
    }
    Ok(hardened)
}

#[cfg(not(unix))]
fn harden_database_sidecars(_: &Path) -> Result<Vec<File>, StoreError> {
    Ok(Vec::new())
}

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
         AND receipt_deadline_ms < ?3
       ORDER BY updated_at_ms, tenant_id, message_id, origin_device_id LIMIT ?2
     )";
const SESSION_BACKLOG_SQL: &str = concat!(
    "SELECT COUNT(*) FROM messages WHERE tenant_id = ?1 AND to_session_id = ?2
     AND status IN ",
    undelivered_statuses!(),
    " AND expires_at_ms > ?3",
);

struct ProcessLock {
    file: File,
}

impl Drop for ProcessLock {
    fn drop(&mut self) {
        // A concurrent fork can retain the file description until exec.
        let _ = self.file.unlock();
    }
}

impl ProcessLock {
    fn acquire(path: &Path) -> Result<Self, StoreError> {
        let file = open_private_file(path)?;
        file.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => StoreError::Busy,
            std::fs::TryLockError::Error(_) => StoreError::Unavailable,
        })?;
        Ok(Self { file })
    }
}

struct Inner {
    connection: Mutex<Connection>,
    /// Closed after `connection`, which is dropped first: see
    /// `harden_database_sidecars`.
    _sidecars: Vec<File>,
    _lock: Option<ProcessLock>,
}

#[derive(Clone)]
pub struct SqliteStore {
    inner: Arc<Inner>,
    clock: Clock,
    policy: Policy,
    retry_busy: bool,
    #[cfg(test)]
    list_work: Arc<Mutex<ListWork>>,
    worker: Arc<tokio::sync::Semaphore>,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ListWork {
    pub preflight_rows: i64,
    pub decoded_rows: usize,
    pub decoded_bytes: usize,
}

#[cfg(test)]
fn record_list_decode(work: &Mutex<ListWork>, bytes: usize) {
    let mut work = work.lock().unwrap();
    work.decoded_rows += 1;
    work.decoded_bytes += bytes;
}

impl SqliteStore {
    pub async fn open(
        path: impl AsRef<Path>,
        clock: Clock,
        policy: Policy,
    ) -> Result<Self, StoreError> {
        validate_policy(&policy)?;
        let path = canonical_database_path(path.as_ref())?;
        let opened = tokio::task::spawn_blocking(move || open_database(&path))
            .await
            .map_err(|_| StoreError::Unavailable)??;
        Ok(Self {
            inner: Arc::new(opened),
            clock,
            policy,
            retry_busy: true,
            #[cfg(test)]
            list_work: Arc::default(),
            worker: Arc::new(tokio::sync::Semaphore::new(1)),
        })
    }

    #[cfg(test)]
    pub(super) async fn open_unlocked_for_test(
        path: impl AsRef<Path>,
        clock: Clock,
        policy: Policy,
    ) -> Result<Self, StoreError> {
        let path = canonical_database_path(path.as_ref())?;
        validate_policy(&policy)?;
        let opened = tokio::task::spawn_blocking(move || open_unlocked_database_for_test(&path))
            .await
            .map_err(|_| StoreError::Unavailable)??;
        Ok(Self {
            inner: Arc::new(opened),
            clock,
            policy,
            retry_busy: false,
            list_work: Arc::default(),
            worker: Arc::new(tokio::sync::Semaphore::new(1)),
        })
    }

    #[cfg(test)]
    pub(super) fn list_work(&self) -> ListWork {
        *self.list_work.lock().unwrap()
    }

    async fn run<T, F>(&self, operation: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: Fn(&mut Connection) -> Result<T, StoreError> + Send + 'static,
    {
        let permit = self
            .worker
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| StoreError::Unavailable)?;
        let inner = self.inner.clone();
        let retry_busy = self.retry_busy;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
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

fn validate_policy(policy: &Policy) -> Result<(), StoreError> {
    let minimum = policy
        .queue_ttl
        .checked_add(Duration::from_millis(2 * CLOCK_SKEW_MS))
        .ok_or(StoreError::InvalidInput)?;
    if policy.terminal_retention < minimum
        || i64::try_from(policy.terminal_retention.as_millis()).is_err()
    {
        return Err(StoreError::InvalidInput);
    }
    Ok(())
}

fn run_with_busy_retry<T, F>(connection: &mut Connection, mut operation: F) -> Result<T, StoreError>
where
    F: FnMut(&mut Connection) -> Result<T, StoreError>,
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
    #[cfg(unix)]
    let parent_existed = parent.exists();
    std::fs::create_dir_all(&parent).map_err(|_| StoreError::Unavailable)?;
    #[cfg(unix)]
    if !parent_existed {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| StoreError::Unavailable)?;
    }
    let parent = std::fs::canonicalize(parent).map_err(|_| StoreError::Unavailable)?;
    Ok(parent.join(file_name))
}

fn open_database(path: &Path) -> Result<Inner, StoreError> {
    let lock_path = lock_path(path);
    let process_lock = ProcessLock::acquire(&lock_path)?;
    // No connection is open yet: these descriptors can be closed at once.
    drop(harden_database_sidecars(path)?);
    drop(open_private_file(path)?);
    let mut connection = Connection::open(path).map_err(map_sql_error)?;
    connection
        .busy_timeout(Duration::ZERO)
        .map_err(map_sql_error)?;
    run_with_busy_retry(&mut connection, |connection| configure_database(connection))?;
    migrate(&mut connection)?;
    recover(&mut connection)?;
    let sidecars = harden_database_sidecars(path)?;
    Ok(Inner {
        connection: Mutex::new(connection),
        _sidecars: sidecars,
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
        _sidecars: Vec::new(),
        _lock: None,
    })
}

fn configure_database(connection: &Connection) -> Result<(), StoreError> {
    connection
        .execute_batch("PRAGMA foreign_keys = ON; PRAGMA secure_delete = ON;")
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

fn migration_version(connection: &Connection) -> Result<i64, StoreError> {
    let has_migration_table: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
            [],
            |row| row.get(0),
        )
        .map_err(map_migration_error)?;
    if !has_migration_table {
        return Ok(0);
    }
    connection
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )
        .map_err(map_migration_error)
}

fn migrate(connection: &mut Connection) -> Result<(), StoreError> {
    let mut current = run_with_busy_retry(connection, |connection| migration_version(connection))?;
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
            if current == 1 {
                tx.execute_batch(GLOBAL_MAINTENANCE_INDEXES)
                    .map_err(map_migration_error)?;
                tx.execute(
                    "INSERT INTO schema_migrations(version, applied_at_ms) VALUES (2, ?1)",
                    params![crate::proto::now_ms() as i64],
                )
                .map_err(map_migration_error)?;
            }
            tx.execute_batch(ORIGIN_SCOPED_MESSAGES)
                .map_err(map_migration_error)?;
            tx.execute(
                "INSERT INTO schema_migrations(version, applied_at_ms) VALUES (?1, ?2)",
                params![3, crate::proto::now_ms() as i64],
            )
            .map_err(map_migration_error)?;
            tx.commit().map_err(map_migration_error)
        })?;
    }
    if current < 4 {
        run_with_busy_retry(connection, |connection| {
            let tx = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_migration_error)?;
            tx.execute_batch(ENDPOINTS).map_err(map_migration_error)?;
            tx.execute(
                "INSERT INTO schema_migrations VALUES (4, ?1)",
                [crate::proto::now_ms() as i64],
            )
            .map_err(map_migration_error)?;
            tx.commit().map_err(map_migration_error)
        })?;
        current = 4;
    }
    if current < 5 {
        run_with_busy_retry(connection, |connection| {
            let tx = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_migration_error)?;
            tx.execute_batch(STORE_HARDENING)
                .map_err(map_migration_error)?;
            tx.execute(
                "INSERT INTO schema_migrations VALUES (5, ?1)",
                [crate::proto::now_ms() as i64],
            )
            .map_err(map_migration_error)?;
            tx.commit().map_err(map_migration_error)
        })?;
        current = 5;
    }
    if current < 6 {
        run_with_busy_retry(connection, |connection| {
            let tx = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_migration_error)?;
            tx.execute_batch(ENDPOINT_UNKNOWN)
                .map_err(map_migration_error)?;
            tx.execute(
                "INSERT INTO schema_migrations VALUES (6, ?1)",
                [crate::proto::now_ms() as i64],
            )
            .map_err(map_migration_error)?;
            tx.commit().map_err(map_migration_error)
        })?;
        current = 6;
    }
    if current < 7 {
        run_with_busy_retry(connection, |connection| {
            let tx = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(map_migration_error)?;
            tx.execute_batch(CANDIDATE_SEEK_INDEXES)
                .map_err(map_migration_error)?;
            tx.execute(
                "INSERT INTO schema_migrations VALUES (7, ?1)",
                [crate::proto::now_ms() as i64],
            )
            .map_err(map_migration_error)?;
            tx.commit().map_err(map_migration_error)
        })?;
    }
    Ok(())
}

fn advance_store_time_floor(tx: &Transaction<'_>, measured: i64) -> Result<i64, StoreError> {
    let floor = store_time_floor(tx)?;
    let now = measured.max(floor);
    if now > floor {
        tx.execute(
            "UPDATE trusted_store_time SET floor_ms = ?1 WHERE singleton = 1",
            [now],
        )
        .map_err(map_sql_error)?;
    }
    Ok(now)
}

/// Persist only a trusted local time sample, including on a domain refusal.
fn persist_store_time_at_least(
    db: &mut Connection,
    clock: &Clock,
    observed: i64,
) -> Result<i64, StoreError> {
    // Own a separate commit: refusal of the business operation must not erase
    // an observed horizon. The caller's serialized, bounded busy retry covers
    // both transactions and resamples the trusted local clock on retry.
    let time_tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(map_sql_error)?;
    let measured = checked_i64(clock.now_ms())?.max(observed);
    let now = advance_store_time_floor(&time_tx, measured)?;
    time_tx.commit().map_err(map_sql_error)?;
    Ok(now)
}

fn persist_store_time(db: &mut Connection, clock: &Clock) -> Result<i64, StoreError> {
    persist_store_time_at_least(db, clock, 0)
}

fn read_transaction<T>(
    db: &mut Connection,
    operation: impl FnOnce(&Transaction<'_>, i64) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
        .map_err(map_sql_error)?;
    // Read-only scans may use only the durable horizon. Sampling a newer raw
    // clock value without persisting it would make rollback revive exclusions.
    let now = store_time_floor(&tx)?;
    let result = operation(&tx, now)?;
    tx.commit().map_err(map_sql_error)?;
    Ok(result)
}

fn timed_transaction<T>(
    db: &mut Connection,
    clock: &Clock,
    operation: impl FnOnce(&Transaction<'_>, i64) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let now = persist_store_time(db, clock)?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(map_sql_error)?;
    let result = operation(&tx, now)?;
    tx.commit().map_err(map_sql_error)?;
    Ok(result)
}

fn store_time_floor(tx: &Transaction<'_>) -> Result<i64, StoreError> {
    tx.query_row(
        "SELECT floor_ms FROM trusted_store_time WHERE singleton = 1",
        [],
        |row| row.get(0),
    )
    .map_err(map_sql_error)
}

fn recover(connection: &mut Connection) -> Result<(), StoreError> {
    run_with_busy_retry(connection, |connection| {
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(map_sql_error)?;
        store_time_floor(&transaction)?;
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
                "UPDATE messages SET delivery_claim_generation = NULL, delivery_claim_nonce = NULL, delivery_written_at_ms = NULL
                 WHERE delivery_claim_generation IS NOT NULL",
                [],
            )
            .map_err(map_sql_error)?;
        transaction
            .execute(
                "UPDATE message_events SET receipt_claim_generation = NULL, receipt_claim_nonce = NULL
                 WHERE receipt_claim_generation IS NOT NULL",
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

fn row_u64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|_| SqlError::IntegralValueOutOfRange(index, value))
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

fn verify_live_lease(
    transaction: &Transaction<'_>,
    lease: &ConnectionLease,
    now: i64,
) -> Result<(), StoreError> {
    verify_lease(transaction, lease)?;
    let not_before = checked_i64(lease.credential.not_before_ms)?;
    let not_after = checked_i64(lease.credential.not_after_ms)?;
    if now < not_before || now >= not_after {
        Err(StoreError::CredentialExpired)
    } else {
        Ok(())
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

pub(in crate::relay) mod relay_connect;

fn connect_bounds(
    device: &AuthenticatedDevice,
    id: &ConnectionId,
) -> Result<(i64, i64), StoreError> {
    validate_text(&device.tenant_id)?;
    validate_text(&device.device_id)?;
    validate_text(&id.0)?;
    let not_before = checked_i64(device.credential.not_before_ms)?;
    let not_after = checked_i64(device.credential.not_after_ms)?;
    if device.credential.signed_bytes.is_empty()
        || device.credential.signed_bytes.len() > 16 * 1024
        || not_before >= not_after
    {
        return Err(StoreError::InvalidInput);
    }
    Ok((not_before, not_after))
}

fn connect_device(
    transaction: &Transaction<'_>,
    now: i64,
    device: &AuthenticatedDevice,
    connection_id: &ConnectionId,
    (not_before, not_after): (i64, i64),
) -> Result<ConnectionLease, StoreError> {
    if now < not_before || now >= not_after {
        return Err(StoreError::CredentialExpired);
    }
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
            "UPDATE messages SET delivery_claim_generation = NULL, delivery_claim_nonce = NULL, delivery_written_at_ms = NULL\n                     WHERE tenant_id = ?1 AND to_device_id = ?2 AND delivery_claim_generation IS NOT NULL",
            params![device.tenant_id, device.device_id],
        )
        .map_err(map_sql_error)?;
    transaction
        .execute(
            "UPDATE message_events SET receipt_claim_generation = NULL, receipt_claim_nonce = NULL\n                     WHERE tenant_id = ?1 AND origin_device_id = ?2 AND receipt_claim_generation IS NOT NULL",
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
    Ok(ConnectionLease {
        tenant_id: device.tenant_id.clone(),
        device_id: device.device_id.clone(),
        credential: device.credential.clone(),
        generation: generation as u64,
        nonce,
    })
}

fn disconnect_device(
    db: &mut Connection,
    lease: &ConnectionLease,
    clock: &Clock,
) -> Result<(), StoreError> {
    timed_transaction(db, clock, |transaction, now| {
        verify_lease(transaction, lease)?;
        transaction
            .execute(
                "UPDATE sessions SET online = 0, last_seen_at_ms = ?3\n                     WHERE tenant_id = ?1 AND owner_device_id = ?2",
                params![lease.tenant_id, lease.device_id, now],
            )
            .map_err(map_sql_error)?;
        transaction
            .execute(
                "UPDATE messages SET delivery_claim_generation = NULL, delivery_claim_nonce = NULL, delivery_written_at_ms = NULL\n                     WHERE tenant_id = ?1 AND to_device_id = ?2 AND delivery_claim_generation IS NOT NULL\n                       AND delivery_claim_generation = ?3 AND delivery_claim_nonce = ?4",
                params![lease.tenant_id, lease.device_id, checked_i64(lease.generation)?, lease.nonce.as_slice()],
            )
            .map_err(map_sql_error)?;
        transaction
            .execute(
                "UPDATE message_events SET receipt_claim_generation = NULL, receipt_claim_nonce = NULL\n                     WHERE tenant_id = ?1 AND receipt_claim_generation IS NOT NULL\n                       AND receipt_claim_generation = ?3 AND receipt_claim_nonce = ?4 AND origin_device_id = ?2",
                params![lease.tenant_id, lease.device_id, checked_i64(lease.generation)?, lease.nonce.as_slice()],
            )
            .map_err(map_sql_error)?;
        transaction
            .execute(
                "UPDATE devices SET active_connection_id = NULL, active_nonce = NULL, online = 0, connected_at_ms = NULL, last_seen_at_ms = ?3\n                     WHERE tenant_id = ?1 AND device_id = ?2",
                params![lease.tenant_id, lease.device_id, now],
            )
            .map_err(map_sql_error)?;
        Ok(())
    })
}

#[allow(async_fn_in_trait)]
impl Store for SqliteStore {
    async fn connect(
        &self,
        device: AuthenticatedDevice,
        connection_id: ConnectionId,
    ) -> Result<ConnectionLease, StoreError> {
        let bounds = connect_bounds(&device, &connection_id)?;
        let clock = self.clock.clone();
        self.run(move |database| {
            timed_transaction(database, &clock, |tx, now| {
                connect_device(tx, now, &device, &connection_id, bounds)
            })
        })
        .await
    }

    async fn disconnect(&self, connection: &ConnectionLease) -> Result<(), StoreError> {
        let lease = connection.clone();
        let clock = self.clock.clone();
        self.run(move |db| disconnect_device(db, &lease, &clock))
            .await
    }

    async fn replace_sessions(
        &self,
        connection: &ConnectionLease,
        manifest: VerifiedManifest,
    ) -> Result<SnapshotResult, StoreError> {
        let VerifiedManifest {
            evidence,
            sessions,
            endpoints,
        } = manifest;
        let expiry = checked_i64(evidence.signed_expires_at_ms)?;
        let not_before = checked_i64(evidence.signer_credential.not_before_ms)?;
        let not_after = checked_i64(evidence.signer_credential.not_after_ms)?;
        if sessions.len().saturating_add(endpoints.len()) > self.policy.max_snapshot_rows
            || evidence.signed_bytes.is_empty()
            || evidence.signer_credential.signed_bytes.is_empty()
            || not_before >= not_after
        {
            return Err(StoreError::InvalidInput);
        }
        let mut bytes = evidence
            .signed_bytes
            .len()
            .checked_add(evidence.signer_credential.signed_bytes.len())
            .ok_or(StoreError::InvalidInput)?;
        let mut unique = HashSet::new();
        for session in &sessions {
            validate_text(&session.id)?;
            validate_text(&session.harness)?;
            if !unique.insert(session.id.as_str()) {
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
        let clock = self.clock.clone();
        self.run(move |database| timed_transaction(database, &clock, |transaction, now| {
            verify_live_lease(transaction, &lease, now)?;
            if evidence.tenant_id != lease.tenant_id || evidence.owner_device_id != lease.device_id
                || evidence.signer_credential != lease.credential
                || expiry > not_after || now >= expiry
            {
                return Err(StoreError::InvalidInput);
            }
            let sequence = evidence.sequence.to_be_bytes();
            let prior: Option<(Vec<u8>, Vec<u8>, i64, bool)> = transaction.query_row(
                "SELECT sequence, signer_credential, signer_not_after_ms,
                    (signed_expires_at_ms = ?3 AND signed_bytes = ?4
                     AND signer_credential = ?5 AND signer_not_before_ms = ?6 AND signer_not_after_ms = ?7)
                 FROM device_manifests WHERE tenant_id = ?1 AND device_id = ?2",
                params![lease.tenant_id, lease.device_id, expiry, evidence.signed_bytes,
                    evidence.signer_credential.signed_bytes, not_before, not_after],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            ).optional().map_err(map_sql_error)?;
            if let Some((prior_sequence, prior_credential, prior_not_after, identical)) = prior {
                if now < prior_not_after {
                    if prior_credential.as_slice()
                        != evidence.signer_credential.signed_bytes.as_slice()
                    {
                        if not_after <= prior_not_after {
                            return Err(StoreError::ManifestConflict);
                        }
                    } else {
                        let prior_sequence: [u8; 8] = prior_sequence
                            .try_into()
                            .map_err(|_| StoreError::Corrupt)?;
                        if sequence < prior_sequence
                            || (sequence == prior_sequence && !identical)
                        {
                            return Err(StoreError::ManifestConflict);
                        }
                    }
                }
            }
            transaction.execute(
                "INSERT INTO device_manifests(tenant_id, device_id, sequence, signed_expires_at_ms,
                    signed_bytes, signer_credential, signer_not_before_ms, signer_not_after_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(tenant_id, device_id) DO UPDATE SET
                    sequence = excluded.sequence, signed_expires_at_ms = excluded.signed_expires_at_ms,
                    signed_bytes = excluded.signed_bytes, signer_credential = excluded.signer_credential,
                    signer_not_before_ms = excluded.signer_not_before_ms,
                    signer_not_after_ms = excluded.signer_not_after_ms",
                params![lease.tenant_id, lease.device_id, sequence.as_slice(), expiry, evidence.signed_bytes,
                    evidence.signer_credential.signed_bytes, not_before, not_after],
            ).map_err(map_sql_error)?;
            transaction
                .execute(
                    "UPDATE sessions SET online = 0, last_seen_at_ms = ?3 WHERE tenant_id = ?1 AND owner_device_id = ?2",
                    params![lease.tenant_id, lease.device_id, now],
                )
                .map_err(map_sql_error)?;
            let mut result = SnapshotResult::default();
            endpoints::replace(transaction, &lease, &endpoints, &mut result)?;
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
            transaction.execute(
                "UPDATE messages SET delivery_claim_generation = NULL, delivery_claim_nonce = NULL,
                    delivery_written_at_ms = NULL
                 WHERE tenant_id = ?1 AND to_device_id = ?2 AND delivery_claim_generation IS NOT NULL
                   AND EXISTS(SELECT 1 FROM sessions s WHERE s.tenant_id = messages.tenant_id
                     AND s.session_id = messages.to_session_id AND s.owner_device_id = ?2 AND s.online = 0)",
                params![lease.tenant_id, lease.device_id],
            ).map_err(map_sql_error)?;
            result.applied.sort();
            result.conflicts.sort();
            Ok(result)
        }))
        .await
    }

    async fn list_sessions(
        &self,
        connection: &ConnectionLease,
    ) -> Result<DirectorySnapshot, StoreError> {
        let lease = connection.clone();
        let clock = self.clock.clone();
        let row_limit = sqlite_limit(self.policy.max_list_rows).min(i64::MAX - 1);
        let byte_limit = sqlite_limit(self.policy.max_list_bytes);
        #[cfg(test)]
        let list_work = self.list_work.clone();
        self.run(move |database| timed_transaction(database, &clock, |transaction, now| {
            verify_live_lease(transaction, &lease, now)?;

            // Only lengths and bounded owner ids enter this preflight; Rust never
            // reads a row of evidence or directory metadata until both caps pass.
            let (rows, bytes): (i64, i64) = transaction.query_row(
                "WITH visible AS MATERIALIZED (
                    SELECT s.owner_device_id, octet_length(s.session_id) + octet_length(s.owner_device_id)
                        + COALESCE(octet_length(s.name), 0) + octet_length(s.harness)
                        + octet_length(s.metadata_json) AS bytes
                    FROM sessions s JOIN device_manifests m
                      ON m.tenant_id = s.tenant_id AND m.device_id = s.owner_device_id
                    WHERE s.tenant_id = ?1 AND s.online = 1 AND m.signed_expires_at_ms > ?2
                    UNION ALL SELECT e.owner_device_id, octet_length(e.endpoint_id)
                    FROM endpoint_directory e WHERE e.tenant_id = ?1 AND e.expires_at_ms > ?2
                    LIMIT ?3
                 )
                 SELECT COUNT(*), COALESCE(SUM(visible.bytes), 0) + (
                    SELECT COALESCE(SUM(octet_length(m.signed_bytes) + octet_length(m.signer_credential)
                        + octet_length(m.tenant_id) + octet_length(m.device_id) + 32), 0)
                    FROM (SELECT DISTINCT owner_device_id FROM visible) v JOIN device_manifests m
                      ON m.tenant_id = ?1 AND m.device_id = v.owner_device_id
                 ) FROM visible",
                params![lease.tenant_id, now, row_limit + 1], |row| Ok((row.get(0)?, row.get(1)?)),
            ).map_err(map_sql_error)?;
            #[cfg(test)]
            { *list_work.lock().unwrap() = ListWork { preflight_rows: rows, ..ListWork::default() }; }
            if rows > row_limit || bytes > byte_limit {
                return Err(StoreError::ListOverflow);
            }

            let sessions = {
                let mut statement = transaction.prepare(
                    "SELECT s.session_id, s.owner_device_id, s.name, s.harness, s.metadata_json
                     FROM sessions s JOIN device_manifests m
                       ON m.tenant_id = s.tenant_id AND m.device_id = s.owner_device_id
                     WHERE s.tenant_id = ?1 AND s.online = 1 AND m.signed_expires_at_ms > ?2 ORDER BY s.session_id",
                ).map_err(map_sql_error)?;
                let rows = statement.query_map(params![lease.tenant_id, now], |row| {
                    let item = DirectoryEntry { id: row.get(0)?, owner_device_id: row.get(1)?, name: row.get(2)?,
                        harness: row.get(3)?, metadata_json: row.get(4)? };
                    #[cfg(test)]
                    record_list_decode(&list_work, item.id.len() + item.owner_device_id.len()
                        + item.name.as_ref().map_or(0, String::len) + item.harness.len() + item.metadata_json.len());
                    Ok(item)
                }).map_err(map_sql_error)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(map_sql_error)?
            };
            let manifests = {
                let mut statement = transaction.prepare(
                    "SELECT m.tenant_id, m.device_id, m.sequence, m.signed_expires_at_ms,
                        m.signed_bytes, m.signer_credential, m.signer_not_before_ms, m.signer_not_after_ms
                     FROM device_manifests m WHERE m.tenant_id = ?1 AND m.signed_expires_at_ms > ?2
                       AND (EXISTS(SELECT 1 FROM sessions s WHERE s.tenant_id = m.tenant_id
                         AND s.owner_device_id = m.device_id AND s.online = 1)
                         OR EXISTS(SELECT 1 FROM endpoint_directory e WHERE e.tenant_id = m.tenant_id
                         AND e.owner_device_id = m.device_id AND e.expires_at_ms > ?2))
                     ORDER BY m.device_id",
                ).map_err(map_sql_error)?;
                let rows = statement.query_map(params![lease.tenant_id, now], |row| {
                    let item = ManifestEvidence {
                        tenant_id: row.get(0)?,
                        owner_device_id: row.get(1)?,
                        sequence: u64::from_be_bytes(row.get(2)?),
                        signed_expires_at_ms: row_u64(row, 3)?,
                        signed_bytes: row.get(4)?,
                        signer_credential: MemberCredentialEvidence {
                            signed_bytes: row.get(5)?,
                            not_before_ms: row_u64(row, 6)?,
                            not_after_ms: row_u64(row, 7)?,
                        },
                    };
                    #[cfg(test)]
                    record_list_decode(&list_work, item.tenant_id.len() + item.owner_device_id.len()
                        + item.signed_bytes.len() + item.signer_credential.signed_bytes.len() + 32);
                    Ok(item)
                }).map_err(map_sql_error)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(map_sql_error)?
            };
            Ok(DirectorySnapshot { sessions, manifests })
        }))
        .await
    }

    async fn submit(
        &self,
        connection: &ConnectionLease,
        message: NewMessage,
    ) -> Result<SubmitOutcome, StoreError> {
        validate_text(&message.id)?;
        validate_text(&message.to_session)?;
        validate_text(&message.expected_recipient_device_id)?;
        validate_text(&message.signed_sender_device_id)?;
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
        let clock = self.clock.clone();
        let ttl_ms = i64::try_from(self.policy.queue_ttl.as_millis())
            .map_err(|_| StoreError::InvalidInput)?;
        let signed_created = checked_i64(message.signed_created_at_ms)?;
        let signed_expiry = checked_i64(message.signed_expires_at_ms)?;
        let cap =
            i64::try_from(self.policy.per_session_cap).map_err(|_| StoreError::InvalidInput)?;
        self.run(move |database| timed_transaction(database, &clock, |transaction, now| {
            verify_live_lease(transaction, &lease, now)?;
            if message.signed_sender_device_id != lease.device_id {
                return Err(StoreError::InvalidInput);
            }
            let envelope_sender = &message.envelope_sender;
            let credential = &envelope_sender.credential;
            let not_before = checked_i64(credential.not_before_ms)?;
            let not_after = checked_i64(credential.not_after_ms)?;
            if envelope_sender.tenant_id != lease.tenant_id || envelope_sender.device_id != lease.device_id
                || not_before >= not_after || credential.signed_bytes.is_empty()
                || credential.signed_bytes.len() > 16 * 1024
            {
                return Err(StoreError::InvalidInput);
            }
            let skew = checked_i64(CLOCK_SKEW_MS)?;
            let creation_deadline = signed_created.checked_add(checked_i64(QUEUE_TTL_MS)?)
                .and_then(|bound| bound.checked_add(skew)).ok_or(StoreError::InvalidInput)?;
            let credential_deadline = not_after.checked_add(skew).ok_or(StoreError::InvalidInput)?;
            let latest_creation = now.checked_add(skew).ok_or(StoreError::InvalidInput)?;
            let credential_start = not_before.saturating_sub(skew);
            if now < credential_start || now >= credential_deadline {
                return Err(StoreError::CredentialExpired);
            }
            if signed_created > latest_creation || signed_created > signed_expiry || signed_expiry > creation_deadline
                || signed_expiry > credential_deadline
                || signed_created < credential_start
                || signed_created >= credential_deadline
            {
                return Err(StoreError::InvalidInput);
            }
            // Ensure the later proof-grace boundary is representable as well.
            let receipt_deadline = signed_expiry.checked_add(skew).ok_or(StoreError::InvalidInput)?;
            expire_due(transaction, now)?;
            mark_expired(transaction, &lease.tenant_id, &message.id, &lease.device_id, now)?;

            let existing: Option<(String, bool)> = transaction
                .query_row(
                    "SELECT status, (to_session_id = ?4 AND to_device_id = ?5 AND from_session IS ?6
                        AND reply_to IS ?7 AND from_mode = ?8 AND payload = ?9 AND signed_created_at_ms = ?10
                        AND signed_expires_at_ms = ?11 AND sender_not_before_ms = ?12
                        AND sender_not_after_ms = ?13 AND sender_credential = ?14)
                     FROM messages WHERE tenant_id = ?1 AND message_id = ?2 AND origin_device_id = ?3",
                    params![lease.tenant_id, message.id, lease.device_id, message.to_session,
                        message.expected_recipient_device_id, message.from_session, message.reply_to,
                        message.from_mode, message.payload, signed_created, signed_expiry,
                        not_before, not_after, credential.signed_bytes],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(map_sql_error)?;
            if let Some((status, identical)) = existing {
                if !identical {
                    return Err(StoreError::MessageConflict);
                }
                let status = MessageStatus::parse(&status)?;
                // Dedup reports current state, not a write of any event.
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
                    "SELECT s.owner_device_id, s.online FROM sessions s JOIN device_manifests m
                       ON m.tenant_id = s.tenant_id AND m.device_id = s.owner_device_id
                     WHERE s.tenant_id = ?1 AND s.session_id = ?2 AND m.signed_expires_at_ms > ?3",
                    params![lease.tenant_id, message.to_session, now],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(map_sql_error)?;
            let (to_device_id, target_online) = target.ok_or(StoreError::NotFound)?;
            if to_device_id != message.expected_recipient_device_id {
                return Err(StoreError::NotFound);
            }
            let backlog: i64 = transaction
                .query_row(
                    SESSION_BACKLOG_SQL,
                    params![lease.tenant_id, message.to_session, now],
                    |row| row.get(0),
                )
                .map_err(map_sql_error)?;
            if backlog >= cap {
                return Err(StoreError::Capacity);
            }
            let expires_at = now.checked_add(ttl_ms).ok_or(StoreError::InvalidInput)?
                .min(not_after).min(signed_expiry);
            if now >= expires_at {
                return Err(StoreError::CredentialExpired);
            }
            let status = if target_online != 0 && backlog == 0 {
                MessageStatus::Accepted
            } else {
                MessageStatus::Queued
            };
            transaction
                .execute(
                    "INSERT INTO messages(tenant_id, message_id, origin_device_id, to_session_id, to_device_id,\n                       from_session, reply_to, from_mode, payload, status, sender_not_after_ms, created_at_ms, updated_at_ms, expires_at_ms,\n                       sender_not_before_ms, sender_credential, signed_created_at_ms, signed_expires_at_ms, receipt_deadline_ms, envelope_commitment)\n                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
                    params![lease.tenant_id, message.id, lease.device_id, message.to_session, to_device_id,
                        message.from_session, message.reply_to, message.from_mode, message.payload,
                        status.as_str(), not_after, now, expires_at, not_before, credential.signed_bytes,
                        signed_created, signed_expiry, receipt_deadline, &Sha256::digest(&message.payload)[..]],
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
            Ok(SubmitOutcome {
                message_id: message.id.clone(),
                status,
                deduplicated: false,
                initial_receipt_token: Some(receipt_token(&lease, message.id.clone(), event_id, status)),
            })
        }))
        .await
    }

    async fn claim_outbound(
        &self,
        connection: &ConnectionLease,
        limit: usize,
    ) -> Result<Vec<Outbound>, StoreError> {
        self.claim(connection, limit, limit, false).await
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
        let clock = self.clock.clone();
        self.run(move |database| timed_transaction(database, &clock, |transaction, now| {
            verify_live_lease(transaction, &lease, now)?;
            match token.kind {
                TokenKind::Delivery => {
                    transaction
                        .execute(
                            "UPDATE messages SET delivery_written_at_ms = ?3\n                             WHERE tenant_id = ?1 AND message_id = ?2\n                               AND delivery_claim_generation = ?4 AND delivery_claim_nonce = ?5 AND origin_device_id = ?6 AND to_device_id = ?7",
                            params![lease.tenant_id, token.message_id, now, checked_i64(lease.generation)?, lease.nonce.as_slice(), token.origin_device_id, lease.device_id],
                        )
                        .map_err(map_sql_error)?;
                }
                kind => {
                    let event_id = token.event_id.ok_or(StoreError::InvalidInput)?;
                    let event_status = token.event_status.ok_or(StoreError::InvalidInput)?;
                    let cursor: Option<(i64, bool)> = transaction
                        .query_row(
                            "SELECT receipt_cursor_event_id, status IN ('delivered','read') FROM messages\n                             WHERE tenant_id = ?1 AND message_id = ?2 AND origin_device_id = ?3",
                            params![lease.tenant_id, token.message_id, lease.device_id],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()
                        .map_err(map_sql_error)?;
                    let (cursor, proof_supersedes_expiry) = cursor.ok_or(StoreError::NotFound)?;
                    if cursor < event_id {
                        let next: i64 = transaction
                            .query_row(
                                "SELECT id FROM message_events WHERE tenant_id = ?1 AND message_id = ?2 AND id > ?3 AND origin_device_id = ?4
                                 AND NOT (receipt_claim_generation IS NULL AND ((status = 'expired' AND ?5)
                                   OR (status = 'accepted' AND ?6)))
                                 ORDER BY id LIMIT 1",
                                params![lease.tenant_id, token.message_id, cursor, lease.device_id, proof_supersedes_expiry, kind == TokenKind::ReceiptPush],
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
            Ok(())
        }))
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
        self.run(move |database| timed_transaction(database, &clock, |transaction, now| {
            verify_live_lease(transaction, &lease, now)?;
            let proof = &receipt.proof;
            // The verified signed origin only selects a candidate. The stored row
            // and recipient role determine authority, never a request routing field.
            type ReceiptRow = (String, String, Vec<u8>, i64);
            let current: Option<ReceiptRow> = transaction
                .query_row(
                    "SELECT to_device_id, to_session_id, envelope_commitment, receipt_deadline_ms FROM messages
                     WHERE tenant_id = ?1 AND message_id = ?2 AND origin_device_id = ?3 AND to_device_id = ?4",
                    params![lease.tenant_id, proof.message_id, proof.origin_device_id, lease.device_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()
                .map_err(map_sql_error)?;
            let (target_device, target_session, commitment, receipt_deadline) = current.ok_or(StoreError::NotFound)?;
            if receipt.lease != lease {
                return Err(StoreError::StaleConnection);
            }
            if proof.tenant_id != lease.tenant_id || proof.recipient_device_id != target_device
                || proof.to_session != target_session || proof.signed_bytes.is_empty()
                || proof.signed_bytes.len() > max_proof_bytes
                || proof.envelope_commitment.as_slice() != commitment
            {
                return Err(StoreError::InvalidInput);
            }
            if !proof.status.requires_recipient_proof() || now > receipt_deadline {
                return Err(StoreError::InvalidTransition);
            }
            expire_due(transaction, now)?;
            let current = if mark_expired(transaction, &lease.tenant_id, &proof.message_id, &proof.origin_device_id, now)? {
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
                return Ok(());
            }
            // A positive recipient observation can supersede relay-local
            // expiry. A refusal cannot revive an already expired message.
            let supersedes_expiry = current == MessageStatus::Expired
                && matches!(proof.status, MessageStatus::Delivered | MessageStatus::Read);
            if !current.permits(proof.status) && !supersedes_expiry {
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
            Ok(())
        }))
        .await
    }

    async fn maintain(&self) -> Result<MaintenanceResult, StoreError> {
        let clock = self.clock.clone();
        let retention = i64::try_from(self.policy.terminal_retention.as_millis())
            .map_err(|_| StoreError::InvalidInput)?;
        self.run(move |database| {
            timed_transaction(database, &clock, |transaction, now| {
                let expired = expire_due(transaction, now)?;
                let cutoff = now.saturating_sub(retention);
                let endpoint = endpoints::maintain(transaction, now, cutoff)?;
                let collected = transaction
                    .execute(GC_SQL, params![cutoff, MAINTENANCE_BATCH_SIZE, now])
                    .map_err(map_sql_error)?;
                Ok(MaintenanceResult {
                    expired: expired.saturating_add(endpoint.expired),
                    collected: collected.saturating_add(endpoint.collected),
                })
            })
        })
        .await
    }
}

impl SqliteStore {
    // Delivery-only and receipt-only claims let the single relay writer give
    // each stream a turn without parking a frame behind an older write.
    async fn claim(
        &self,
        connection: &ConnectionLease,
        delivery_limit: usize,
        total_limit: usize,
        pushes_only: bool,
    ) -> Result<Vec<Outbound>, StoreError> {
        if delivery_limit == 0 && total_limit == 0 {
            return Ok(Vec::new());
        }
        let lease = connection.clone();
        let clock = self.clock.clone();
        self.run(move |database| timed_transaction(database, &clock, |transaction, now| {
            verify_live_lease(transaction, &lease, now)?;
            expire_due(transaction, now)?;
            let mut candidates = Vec::new();
            if delivery_limit > 0 {
                let mut statement = transaction
                    .prepare(
                        concat!(
                            "SELECT messages.message_id, messages.to_session_id, messages.from_session, messages.reply_to,\n                                messages.from_mode, messages.payload, messages.status, messages.origin_device_id,
                                messages.to_device_id, messages.sender_not_before_ms, messages.sender_not_after_ms,
                                messages.sender_credential, messages.signed_created_at_ms, messages.signed_expires_at_ms,
                                messages.expires_at_ms, messages.created_at_ms\n                         FROM messages JOIN sessions\n                           ON sessions.tenant_id = messages.tenant_id AND sessions.session_id = messages.to_session_id\n                         WHERE messages.tenant_id = ?1 AND messages.to_device_id = ?2\n                           AND sessions.owner_device_id = ?2 AND sessions.online = 1\n                           AND messages.status IN ",
                            undelivered_statuses!(),
                            " AND messages.expires_at_ms > ?3\n                           AND messages.delivery_claim_generation IS NULL\n                         ORDER BY messages.created_at_ms, messages.message_id, messages.origin_device_id LIMIT ?4",
                        ),
                    )
                    .map_err(map_sql_error)?;
                let rows = statement
                    .query_map(params![lease.tenant_id, lease.device_id, now, sqlite_limit(delivery_limit)], |row| {
                        let message_id: String = row.get(0)?;
                        let origin_device_id: String = row.get(7)?;
                        let token = delivery_token(&lease, message_id.clone(), origin_device_id.clone());
                        Ok((DeliveryAttempt {
                            message_id,
                            origin_device_id,
                            recipient_device_id: row.get(8)?,
                            sender_credential: MemberCredentialEvidence {
                                not_before_ms: row_u64(row, 9)?,
                                not_after_ms: row_u64(row, 10)?,
                                signed_bytes: row.get(11)?,
                            },
                            signed_created_at_ms: row_u64(row, 12)?,
                            signed_expires_at_ms: row_u64(row, 13)?,
                            dispatch_deadline_ms: row_u64(row, 14)?,
                            store_created_at_ms: row_u64(row, 15)?,
                            to_session: row.get(1)?,
                            from_session: row.get(2)?,
                            reply_to: row.get(3)?,
                            from_mode: row.get(4)?,
                            payload: row.get(5)?,
                            token,
                        }, row.get::<_, String>(6)?))
                    })
                    .map_err(map_sql_error)?;
                for row in rows {
                    candidates.push(row.map_err(map_sql_error)?);
                }
            }
            let mut outbound = Vec::new();
            for (attempt, status_text) in candidates {
                let message_id = &attempt.message_id;
                let origin_device_id = &attempt.origin_device_id;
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
                    outbound.push(Outbound::Delivery(attempt));
                }
            }
            if outbound.len() < total_limit {
                let remaining = total_limit - outbound.len();
                let mut receipts = Vec::new();
                {
                    let mut statement = transaction
                        .prepare(
                            concat!(
                                "SELECT events.id, events.message_id, events.status, events.recipient_proof,
                                    messages.to_device_id, messages.to_session_id,
                                    CASE WHEN events.recipient_proof IS NOT NULL THEN messages.envelope_commitment END\n                             FROM message_events events JOIN messages\n                               ON messages.tenant_id = events.tenant_id AND messages.message_id = events.message_id AND messages.origin_device_id = events.origin_device_id\n                             WHERE events.tenant_id = ?1 AND events.origin_device_id = ?2\n                               AND messages.origin_device_id = ?2\n                               AND NOT (messages.status IN ",
                                undelivered_statuses!(),
                                " AND messages.expires_at_ms <= ?4)\n                               AND events.id > messages.receipt_cursor_event_id\n                               AND events.receipt_claim_generation IS NULL\n                               AND events.id = (SELECT MIN(next.id) FROM message_events next\n                                 WHERE next.tenant_id = events.tenant_id AND next.message_id = events.message_id AND next.origin_device_id = events.origin_device_id\n                                   AND next.id > messages.receipt_cursor_event_id
                                   AND NOT (next.receipt_claim_generation IS NULL AND
                                     ((next.status = 'expired' AND messages.status IN ('delivered','read'))
                                      OR (next.status = 'accepted' AND ?5))))\n                             ORDER BY events.id LIMIT ?3",
                            ),
                        )
                        .map_err(map_sql_error)?;
                    let rows = statement
                        .query_map(params![lease.tenant_id, lease.device_id, sqlite_limit(remaining), now, pushes_only], |row| {
                            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
                                row.get::<_, Option<Vec<u8>>>(3)?, row.get::<_, String>(4)?, row.get::<_, String>(5)?,
                                row.get::<_, Option<Vec<u8>>>(6)?))
                        })
                        .map_err(map_sql_error)?;
                    for row in rows {
                        receipts.push(row.map_err(map_sql_error)?);
                    }
                }
                for (event_id, message_id, status, signed_bytes, recipient_device_id, to_session, commitment) in receipts {
                    let status = MessageStatus::parse(&status)?;
                    let proof = match (signed_bytes, commitment) {
                        (Some(signed_bytes), Some(commitment)) if status.requires_recipient_proof() => Some(StoredRecipientProof {
                            tenant_id: lease.tenant_id.clone(),
                            message_id: message_id.clone(),
                            origin_device_id: lease.device_id.clone(),
                            recipient_device_id,
                            to_session,
                            status,
                            envelope_commitment: commitment.try_into().map_err(|_| StoreError::Corrupt)?,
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
                        let mut token = receipt_token(&lease, message_id.clone(), event_id, status);
                        if pushes_only {
                            token.kind = TokenKind::ReceiptPush;
                        }
                        outbound.push(Outbound::Receipt(ReceiptAttempt { message_id, status, proof, token }));
                    }
                }
            }
            Ok(outbound)
        }))
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn sqlite_store_reopens_with_owner_fd_still_inherited() {
        // Regression: a concurrent fork can retain the lock fd until exec.
        let dir = crate::relay::tests::TempDir::new();
        let path = dir.0.join("relay.sqlite3");
        let clock = Clock::manual_for_test();
        clock.resume_at(1_000);
        let first = SqliteStore::open(&path, clock.clone(), Policy::default())
            .await
            .unwrap();
        let inherited = first
            .inner
            ._lock
            .as_ref()
            .unwrap()
            .file
            .try_clone()
            .unwrap();
        drop(first);
        let second = SqliteStore::open(&path, clock.clone(), Policy::default())
            .await
            .expect("reopen while the previous owner's fd is inherited");
        drop(inherited);
        assert!(matches!(
            SqliteStore::open(&path, clock, Policy::default()).await,
            Err(StoreError::Busy)
        ));
        drop(second);
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_store_sidecar_paths_preserve_non_utf8_bytes() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let path = PathBuf::from(std::ffi::OsString::from_vec(b"relay-\xff.sqlite3".to_vec()));
        assert_eq!(
            database_sidecar_path(&path, "-wal").as_os_str().as_bytes(),
            b"relay-\xff.sqlite3-wal"
        );
        assert_eq!(
            database_sidecar_path(&path, "-shm").as_os_str().as_bytes(),
            b"relay-\xff.sqlite3-shm"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sqlite_store_rejects_sidecar_symlinks_before_opening_database() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = crate::relay::tests::TempDir::new();
        let path = dir.0.join("relay.sqlite3");
        let target = dir.0.join("target");
        std::fs::write(&target, b"target").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&target, database_sidecar_path(&path, "-wal")).unwrap();

        assert!(matches!(
            SqliteStore::open(&path, Clock::manual_for_test(), Policy::default()).await,
            Err(StoreError::Unavailable)
        ));
        assert!(
            !path.exists(),
            "database was opened before rejecting its sidecar"
        );
        assert_eq!(
            std::fs::metadata(target).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sqlite_store_hardens_sidecars_created_during_open() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::relay::tests::TempDir::new();
        let path = dir.0.join("relay.sqlite3");
        let _store = SqliteStore::open(&path, Clock::manual_for_test(), Policy::default())
            .await
            .unwrap();
        let sidecars = ["-wal", "-shm"]
            .into_iter()
            .map(|suffix| database_sidecar_path(&path, suffix))
            .filter(|sidecar| sidecar.exists())
            .collect::<Vec<_>>();

        assert!(
            !sidecars.is_empty(),
            "opening the store created no sidecars"
        );
        for sidecar in sidecars {
            assert_eq!(
                std::fs::metadata(&sidecar).unwrap().permissions().mode() & 0o777,
                0o600,
                "{} was not private",
                sidecar.display()
            );
        }
    }

    /// SQLite marks a WAL database as in use with a POSIX lock on its `-shm`
    /// file, and a process loses such a lock when it closes any descriptor
    /// of that file. Hardening the sidecars after the connection had opened
    /// them closed one. A second process that then opened the database (a
    /// `sqlite3` shell, a backup, a test reading the relay's tables) took it
    /// for unused and truncated the `-shm` file, and the relay died of
    /// SIGBUS if it touched its mapping of that file just then.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sqlite_store_keeps_sqlites_in_use_lock_on_the_shared_memory_file() {
        use std::os::fd::AsRawFd;

        let dir = crate::relay::tests::TempDir::new();
        let path = dir.0.join("relay.sqlite3");
        let store = SqliteStore::open(&path, Clock::manual_for_test(), Policy::default())
            .await
            .unwrap();
        // Would a write lock on any part of the file be refused? Asked for an
        // open file description of its own, which conflicts with the POSIX
        // locks of every process, this one included.
        let shm = OpenOptions::new()
            .read(true)
            .write(true)
            .open(database_sidecar_path(&path, "-shm"))
            .unwrap();
        // SAFETY: an all-zero `flock` is a valid value of this plain C struct.
        let mut held: libc::flock = unsafe { std::mem::zeroed() };
        held.l_type = libc::F_WRLCK as libc::c_short;
        held.l_whence = libc::SEEK_SET as libc::c_short;
        // SAFETY: F_OFD_GETLK reads and writes only the live `held`.
        let asked = unsafe { libc::fcntl(shm.as_raw_fd(), libc::F_OFD_GETLK, &mut held) };
        assert_eq!(asked, 0, "{}", std::io::Error::last_os_error());
        assert_ne!(
            held.l_type,
            libc::F_UNLCK as libc::c_short,
            "the process with the store open holds no lock on the -shm file"
        );
        // The store first: closing `shm` is what would take its lock away.
        drop(store);
        drop(shm);
    }

    #[test]
    fn sqlite_store_enables_secure_delete() {
        let dir = crate::relay::tests::TempDir::new();
        let path = dir.0.join("relay.sqlite3");
        let connection = Connection::open(path).unwrap();
        configure_database(&connection).unwrap();
        assert_eq!(
            connection
                .query_row("PRAGMA secure_delete", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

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
