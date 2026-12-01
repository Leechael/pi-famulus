use super::*;
use crate::clock::Clock;
use rusqlite::{params, Connection, Error as SqlError, ErrorCode, OptionalExtension, Transaction};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SCHEMA_VERSION: i64 = 1;
const INITIAL_MIGRATION: &str = include_str!("migrations/001_initial.sql");

struct ProcessLock {
    _guard: Mutex<fd_lock::RwLockWriteGuard<'static, File>>,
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
        let lock: &'static mut fd_lock::RwLock<File> =
            Box::leak(Box::new(fd_lock::RwLock::new(file)));
        let guard = lock.try_write().map_err(|error| {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                StoreError::Busy
            } else {
                StoreError::Unavailable
            }
        })?;
        Ok(Self {
            _guard: Mutex::new(guard),
        })
    }
}

struct Inner {
    connection: Mutex<Connection>,
    _lock: ProcessLock,
}

#[derive(Clone)]
pub struct SqliteStore {
    inner: Arc<Inner>,
    clock: Clock,
    policy: Policy,
}

impl SqliteStore {
    pub async fn open(
        path: impl AsRef<Path>,
        clock: Clock,
        policy: Policy,
    ) -> Result<Self, StoreError> {
        let path = path.as_ref().to_path_buf();
        let opened = tokio::task::spawn_blocking(move || open_database(&path))
            .await
            .map_err(|_| StoreError::Unavailable)??;
        Ok(Self {
            inner: Arc::new(opened),
            clock,
            policy,
        })
    }

    async fn run<T, F>(&self, operation: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
    {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let mut connection = inner.connection.lock().map_err(|_| StoreError::Corrupt)?;
            operation(&mut connection)
        })
        .await
        .map_err(|_| StoreError::Unavailable)?
    }
}

fn open_database(path: &Path) -> Result<Inner, StoreError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|_| StoreError::Unavailable)?;
    }
    let lock_path = lock_path(path);
    let process_lock = ProcessLock::acquire(&lock_path)?;
    let mut connection = Connection::open(path).map_err(map_sql_error)?;
    connection
        .busy_timeout(Duration::from_secs(2))
        .map_err(map_sql_error)?;
    connection
        .execute_batch(
            "PRAGMA foreign_keys = ON;\nPRAGMA journal_mode = WAL;\nPRAGMA synchronous = FULL;",
        )
        .map_err(map_sql_error)?;
    migrate(&mut connection)?;
    recover(&mut connection)?;
    Ok(Inner {
        connection: Mutex::new(connection),
        _lock: process_lock,
    })
}

fn lock_path(path: &Path) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(".lock");
    PathBuf::from(value)
}

fn migrate(connection: &mut Connection) -> Result<(), StoreError> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (\n                version INTEGER PRIMARY KEY,\n                applied_at_ms INTEGER NOT NULL\n            );",
        )
        .map_err(|_| StoreError::Migration)?;
    let current: i64 = connection
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )
        .map_err(map_sql_error)?;
    if current > SCHEMA_VERSION {
        return Err(StoreError::SchemaTooNew);
    }
    if current == 0 {
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| StoreError::Migration)?;
        transaction
            .execute_batch(INITIAL_MIGRATION)
            .map_err(|_| StoreError::Migration)?;
        transaction
            .execute(
                "INSERT INTO schema_migrations(version, applied_at_ms) VALUES (?1, ?2)",
                params![SCHEMA_VERSION, crate::proto::now_ms() as i64],
            )
            .map_err(|_| StoreError::Migration)?;
        transaction.commit().map_err(|_| StoreError::Migration)?;
    }
    Ok(())
}

fn recover(connection: &mut Connection) -> Result<(), StoreError> {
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
                    "INSERT OR IGNORE INTO tenants(id, created_at_ms) VALUES (?1, ?2)",
                    params![device.tenant_id, now],
                )
                .map_err(map_sql_error)?;
            transaction
                .execute(
                    "INSERT OR IGNORE INTO devices(tenant_id, device_id, credential_not_after_ms, online, last_seen_at_ms)\n                     VALUES (?1, ?2, ?3, 0, ?4)",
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
                    "UPDATE message_events SET receipt_claim_generation = NULL, receipt_claim_nonce = NULL\n                     WHERE tenant_id = ?1 AND message_id IN (\n                       SELECT message_id FROM messages WHERE tenant_id = ?1 AND origin_device_id = ?2\n                     )",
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
                tenant_id: device.tenant_id,
                device_id: device.device_id,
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
                    "UPDATE message_events SET receipt_claim_generation = NULL, receipt_claim_nonce = NULL\n                     WHERE tenant_id = ?1 AND receipt_claim_generation = ?3 AND receipt_claim_nonce = ?4\n                       AND message_id IN (SELECT message_id FROM messages WHERE tenant_id = ?1 AND origin_device_id = ?2)",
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
            for session in sessions {
                let owner: Option<String> = transaction
                    .query_row(
                        "SELECT owner_device_id FROM sessions WHERE tenant_id = ?1 AND session_id = ?2",
                        params![lease.tenant_id, session.id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(map_sql_error)?;
                if owner.as_deref().is_some_and(|owner| owner != lease.device_id) {
                    result.conflicts.push(session.id);
                    continue;
                }
                transaction
                    .execute(
                        "INSERT INTO sessions(tenant_id, session_id, owner_device_id, name, harness, metadata_json, online, last_seen_at_ms)\n                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7)\n                         ON CONFLICT(tenant_id, session_id) DO UPDATE SET\n                           name = excluded.name, harness = excluded.harness, metadata_json = excluded.metadata_json,\n                           online = 1, last_seen_at_ms = excluded.last_seen_at_ms\n                         WHERE sessions.owner_device_id = excluded.owner_device_id",
                        params![lease.tenant_id, session.id, lease.device_id, session.name, session.harness, session.metadata_json, now],
                    )
                    .map_err(map_sql_error)?;
                result.applied.push(session.id);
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

    async fn submit(&self, _: &ConnectionLease, _: NewMessage) -> Result<SubmitOutcome, StoreError> {
        Err(StoreError::Unavailable)
    }

    async fn claim_outbound(&self, _: &ConnectionLease, _: usize) -> Result<Vec<Outbound>, StoreError> {
        Err(StoreError::Unavailable)
    }

    async fn confirm_outbound(&self, _: &ConnectionLease, _: OutboundToken) -> Result<(), StoreError> {
        Err(StoreError::Unavailable)
    }

    async fn acknowledge(&self, _: &ConnectionLease, _: DeliveryReceipt) -> Result<(), StoreError> {
        Err(StoreError::Unavailable)
    }

    async fn maintain(&self) -> Result<MaintenanceResult, StoreError> {
        Err(StoreError::Unavailable)
    }
}
