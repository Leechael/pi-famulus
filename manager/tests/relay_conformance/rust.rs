use super::suite::*;
use pi_famulus::intercom::mesh::identity::{self, join_local, InitializedMesh, RootAuthority};
use pi_famulus::relay::conformance::{
    AdmissionFailure, Event, Failure, Listener, Peer, Prepared, Socket,
};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

const NOW: u64 = 1_000_000;
const VALIDITY: u64 = 60 * 24 * 60 * 60 * 1_000;
const LIMIT: Duration = Duration::from_secs(5);

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct RustRelay {
    listener: Option<Listener>,
    scratch: Scratch,
    roots: Vec<Vec<u8>>,
    available: VecDeque<InitializedMesh>,
    tenants: HashMap<String, RootAuthority>,
    peers: HashMap<String, Arc<Peer>>,
    targets: HashMap<(String, String), Arc<Peer>>,
    submissions: HashMap<(String, String, String, String), Arc<Prepared>>,
    accepted: HashMap<String, Arc<Prepared>>,
    probe: identity::DeviceIdentity,
}

struct RustClient {
    socket: Socket,
    peer: Arc<Peer>,
    tenant: String,
    device: String,
}

impl RustRelay {
    async fn start() -> Self {
        super::require_opt_in();
        let scratch = Scratch(
            std::env::temp_dir().join(format!("relay-conformance-{}", uuid::Uuid::new_v4())),
        );
        std::fs::create_dir(&scratch.0).unwrap();
        // Configure both tenant roots before serving, including the root the
        // auth suite only creates after the first tenant is already online.
        let available: VecDeque<_> = (0..2)
            .map(|i| {
                RootAuthority::init(
                    &scratch.0.join(format!("root-{i}")),
                    &format!("root-{i}"),
                    NOW,
                    VALIDITY,
                )
                .unwrap()
            })
            .collect();
        let roots: Vec<_> = available
            .iter()
            .map(|mesh| mesh.authority.root_spki().to_vec())
            .collect();
        let probe = RootAuthority::init(&scratch.0.join("unenrolled"), "unenrolled", NOW, VALIDITY)
            .unwrap()
            .device;
        let listener = Listener::start(&scratch.0.join("relay.sqlite3"), roots.clone(), NOW).await;
        Self {
            listener: Some(listener),
            scratch,
            roots,
            available,
            probe,
            tenants: HashMap::new(),
            peers: HashMap::new(),
            targets: HashMap::new(),
            submissions: HashMap::new(),
            accepted: HashMap::new(),
        }
    }

    fn listener(&self) -> &Listener {
        self.listener.as_ref().unwrap()
    }

    async fn stop(mut self) {
        self.listener.take().unwrap().stop().await;
    }
}

impl From<Failure> for RelayFailure {
    fn from(failure: Failure) -> Self {
        Self {
            code: failure.code,
            message: failure.message,
        }
    }
}

impl RelayUnderTest for RustRelay {
    type Client = RustClient;

    async fn create_tenant(&mut self) -> String {
        let authority = self
            .available
            .pop_front()
            .expect("preconfigured tenant root")
            .authority;
        let tenant = identity::fingerprint(authority.root_spki());
        assert!(self.tenants.insert(tenant.clone(), authority).is_none());
        tenant
    }

    async fn enroll(&mut self, tenant: &str, name: &str) -> Identity {
        let now = self.listener().now();
        let authority = self.tenants.get_mut(tenant).unwrap();
        let invite = authority.create_invite(now, VALIDITY, vec![]).unwrap();
        let state = self.scratch.0.join(uuid::Uuid::new_v4().to_string());
        let joined = join_local(&state, invite.expose_secret(), name, now).unwrap();
        let member = authority
            .admit_first(
                joined.credential.as_bytes(),
                joined.device.spki(),
                now,
                VALIDITY,
            )
            .unwrap();
        let device = identity::fingerprint(joined.device.spki());
        let credential = serde_json::to_string(member.as_bytes()).unwrap();
        let peer = Peer::new(
            state,
            authority.root_spki().to_vec(),
            joined.device,
            member.as_bytes().to_vec(),
        );
        assert!(self.peers.insert(device.clone(), Arc::new(peer)).is_none());
        Identity {
            tenant: tenant.into(),
            device,
            credential,
        }
    }

    async fn connect(&mut self, identity: &Identity) -> Result<RustClient, ConnectFailure> {
        let peer = self.peers.get(&identity.device);
        let listener = self.listener();
        let member: Vec<u8> = if identity.credential.is_empty() {
            Vec::new()
        } else {
            serde_json::from_str(&identity.credential).unwrap()
        };
        let result = match peer {
            Some(peer) => peer.connect(listener, &member).await,
            // Use a trusted root name but present no Member, so admission
            // cannot reject merely on an unknown root name.
            None => listener.connect(&self.roots[0], &self.probe, &member).await,
        };
        match result {
            Ok(socket) => Ok(RustClient {
                socket,
                peer: peer.expect("unknown device admitted").clone(),
                tenant: identity.tenant.clone(),
                device: identity.device.clone(),
            }),
            Err(AdmissionFailure::Rejected) => Err(ConnectFailure::Unauthenticated),
            Err(error) => Err(ConnectFailure::Other(RelayFailure {
                code: "connect".into(),
                message: format!("{error:?}"),
            })),
        }
    }

    async fn disconnect(&mut self, client: RustClient) {
        drop(client);
    }

    async fn advertise(&mut self, client: &mut RustClient, session: &str) {
        client
            .socket
            .advertise(&client.peer, self.listener().now(), session)
            .await;
        self.targets
            .retain(|_, peer| !Arc::ptr_eq(peer, &client.peer));
        self.targets
            .insert((client.tenant.clone(), session.into()), client.peer.clone());
    }

    async fn wait_until_offline(&mut self, tenant: &str, device: &str) {
        // Read-only synchronization barrier: an absent directory row alone
        // would also be true for a device that never advertised a session.
        let db = rusqlite::Connection::open_with_flags(
            self.scratch.0.join("relay.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        tokio::time::timeout(LIMIT, async {
            loop {
                let online: bool = db
                    .query_row(
                        "SELECT online FROM devices WHERE tenant_id = ?1 AND device_id = ?2",
                        [tenant, device],
                        |row| row.get(0),
                    )
                    .unwrap();
                if !online {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("relay did not retire the disconnected device");
    }

    async fn list_sessions(&mut self, client: &mut RustClient) -> Vec<String> {
        client
            .socket
            .list(&client.peer, self.listener().now())
            .await
    }

    async fn send(
        &mut self,
        client: &mut RustClient,
        message_id: &str,
        to: &str,
        body: &str,
    ) -> Result<SendOutcome, RelayFailure> {
        let now = self.listener().now();
        let target = self
            .targets
            .get(&(client.tenant.clone(), to.into()))
            // The suite can name a foreign session. Use its actual recipient
            // key so tenant isolation, not a mismatched recipient, is tested.
            .or_else(|| {
                self.targets
                    .iter()
                    .find_map(|((_, session), peer)| (session == to).then_some(peer))
            })
            .unwrap_or(&client.peer);
        // Keep exact signed/ciphertext bytes on an identical retry.
        let key = (
            client.device.clone(),
            message_id.into(),
            to.into(),
            body.into(),
        );
        let submission = self
            .submissions
            .entry(key)
            .or_insert_with(|| Arc::new(client.peer.prepare(target, now, message_id, to, body)));
        let (message_id, status) = client.socket.send(submission).await?;
        self.accepted
            .entry(message_id.clone())
            .or_insert_with(|| submission.clone());
        Ok(SendOutcome { message_id, status })
    }

    async fn receive(&mut self, client: &mut RustClient, timeout: Duration) -> Option<RelayEvent> {
        Some(
            match client
                .socket
                .receive(&client.peer, self.listener().now(), timeout)
                .await?
            {
                Event::Delivery { message_id, body } => {
                    RelayEvent::Delivery(Delivery { message_id, body })
                }
                Event::Receipt { message_id, status } => {
                    RelayEvent::Receipt(Receipt { message_id, status })
                }
            },
        )
    }

    async fn acknowledge(
        &mut self,
        client: &mut RustClient,
        message_id: &str,
        status: &str,
    ) -> Result<(), RelayFailure> {
        client
            .socket
            .acknowledge(&client.peer, &self.accepted[message_id], status)
            .await?;
        Ok(())
    }

    async fn ensure_later_submission_time(&mut self, _tenant: &str, _earlier_message_id: &str) {
        self.listener().tick(Duration::from_millis(1));
    }

    async fn advance_clock(&mut self, duration: Duration) {
        // Reopen the same Store just as the Go adapter restarts its server;
        // advance virtual time instead of editing queued rows' deadlines.
        let listener = self.listener.take().unwrap();
        let now = listener.now() + u64::try_from(duration.as_millis()).unwrap();
        listener.stop().await;
        self.listener = Some(
            Listener::start(
                &self.scratch.0.join("relay.sqlite3"),
                self.roots.clone(),
                now,
            )
            .await,
        );
    }
}

macro_rules! case {
    ($name:ident, $case:ident) => {
        #[tokio::test]
        #[ignore = "requires PI_FAMULUS_RELAY_CONFORMANCE=1"]
        async fn $name() {
            let mut relay = RustRelay::start().await;
            $crate::suite::$case(&mut relay).await;
            relay.stop().await;
        }
    };
}

case!(rust_relay_queues_for_offline_recipients, queueing);
case!(rust_relay_expires_queued_messages_after_seven_days, expiry);
case!(
    rust_relay_backfills_receipts_when_sender_reconnects,
    receipt_backfill
);
case!(
    rust_relay_rejects_the_1001st_message_without_dropping_oldest,
    backlog_cap
);
case!(
    rust_relay_preserves_causal_fifo_and_deduplicates_message_ids,
    ordering_and_dedup
);
case!(
    rust_relay_upserts_lists_and_removes_directory_rows,
    directory_lifecycle
);
case!(
    rust_relay_enforces_authentication_and_tenant_boundaries,
    auth_boundary
);
