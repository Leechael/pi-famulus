use super::sqlite::SqliteStore;
use super::*;
use crate::clock::Clock;
use std::path::PathBuf;

struct TestPath(PathBuf);

impl TestPath {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pi-famulus-relay-store-{name}-{}-{}.sqlite3",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        Self(path)
    }
}

impl Drop for TestPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(format!("{}.lock", self.0.display()));
        let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
        let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
    }
}

fn clock_at(now_ms: u64) -> Clock {
    let clock = Clock::manual_for_test();
    clock.resume_at(now_ms);
    clock
}

fn device(tenant: &str, device: &str, not_after_ms: u64) -> AuthenticatedDevice {
    AuthenticatedDevice {
        tenant_id: tenant.into(),
        device_id: device.into(),
        credential_not_after_ms: not_after_ms,
    }
}

fn session(id: &str) -> SessionAdvertisement {
    SessionAdvertisement {
        id: id.into(),
        name: Some(id.into()),
        harness: "pi".into(),
        metadata_json: "{}".into(),
    }
}

async fn connect(
    store: &SqliteStore,
    tenant: &str,
    device_id: &str,
    connection_id: &str,
) -> ConnectionLease {
    store
        .connect(
            device(tenant, device_id, 10_000_000_000),
            ConnectionId(connection_id.into()),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn sqlite_store_snapshot_replaces_visible_rows_and_disconnect_hides_them() {
    let path = TestPath::new("snapshot");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let observer = connect(&store, "tenant", "observer", "observer-1").await;
    let target = connect(&store, "tenant", "target", "target-1").await;

    store
        .replace_sessions(&target, vec![session("pi/old")])
        .await
        .unwrap();
    assert_eq!(
        store
            .list_sessions(&observer)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        vec!["pi/old"]
    );
    store
        .replace_sessions(&target, vec![session("pi/new")])
        .await
        .unwrap();
    assert_eq!(
        store
            .list_sessions(&observer)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        vec!["pi/new"]
    );
    store.disconnect(&target).await.unwrap();
    assert!(store.list_sessions(&observer).await.unwrap().is_empty());
}

#[tokio::test]
async fn sqlite_store_replaced_connection_becomes_stale() {
    let path = TestPath::new("stale");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let observer = connect(&store, "tenant", "observer", "observer").await;
    let old = connect(&store, "tenant", "target", "reused-id").await;
    store
        .replace_sessions(&old, vec![session("pi/target")])
        .await
        .unwrap();
    let current = connect(&store, "tenant", "target", "reused-id").await;
    store
        .replace_sessions(&current, vec![session("pi/target")])
        .await
        .unwrap();

    assert_eq!(store.disconnect(&old).await, Err(StoreError::StaleConnection));
    assert_eq!(
        store.replace_sessions(&old, vec![]).await,
        Err(StoreError::StaleConnection)
    );
    assert_eq!(
        store
            .list_sessions(&observer)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        vec!["pi/target"]
    );
}

#[tokio::test]
async fn sqlite_store_partial_snapshot_preserves_foreign_owner() {
    let path = TestPath::new("partial-snapshot");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let first = connect(&store, "tenant", "first", "first").await;
    let second = connect(&store, "tenant", "second", "second").await;
    store
        .replace_sessions(&first, vec![session("pi/owned")])
        .await
        .unwrap();

    let result = store
        .replace_sessions(
            &second,
            vec![session("pi/owned"), session("pi/valid")],
        )
        .await
        .unwrap();
    assert_eq!(result.applied, vec!["pi/valid"]);
    assert_eq!(result.conflicts, vec!["pi/owned"]);
    let rows = store.list_sessions(&first).await.unwrap();
    assert_eq!(
        rows.into_iter()
            .map(|entry| (entry.id, entry.owner_device_id))
            .collect::<Vec<_>>(),
        vec![
            ("pi/owned".into(), "first".into()),
            ("pi/valid".into(), "second".into())
        ]
    );
}

#[tokio::test]
async fn sqlite_store_process_lock_is_exclusive() {
    let path = TestPath::new("lock");
    let first = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    assert!(matches!(
        SqliteStore::open(&path.0, clock_at(1_000), Policy::default()).await,
        Err(StoreError::Busy)
    ));
    drop(first);
    SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
}
