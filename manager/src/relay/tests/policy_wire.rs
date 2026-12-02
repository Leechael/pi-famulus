use super::*;
use crate::relay::{
    client::Client,
    directory::Directory,
    endpoint,
    manifest::{self, Publisher, Row},
    policy::{
        Action, Authenticator, Authorizer, DeliveryKind, EnrolledTenants, InNetwork,
        MemberAuthenticator, PolicyError, Principal, PrincipalKind, RelayPolicy, TenantResolver,
        VerifiedAdmission,
    },
    submission::{Routing, Submission},
    wire::{Outcome, Push, Request, VERSION},
};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
    Mutex as SyncMutex,
};

const TARGET: &str = "pi/policy";
const ENDPOINT: &str = "webhook/policy";

fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

async fn connect(f: &Fixture, root: &[u8], device: &DeviceIdentity, member: &[u8]) -> Client {
    Client::connect(f.addr, f.pin, root, device, member)
        .await
        .unwrap()
}

fn snapshot(f: &Fixture, mesh: &InitializedMesh, plaintext: bool) -> (endpoint::Address, Request) {
    let address = endpoint::Address {
        id: ENDPOINT.into(),
        owner: identity::fingerprint(mesh.device.spki()),
        generation: uuid::Uuid::new_v4(),
    };
    let state = f.temp.0.join(&address.owner);
    std::fs::create_dir_all(&state).unwrap();
    let mut rows = vec![Row {
        id: TARGET.into(),
        name: None,
        harness: "pi".into(),
        cwd: None,
        plaintext: None,
        endpoint: None,
    }];
    if plaintext {
        rows.push(manifest::endpoint_row(address.clone(), "machine"));
    }
    let doc = Publisher {
        state: &state,
        root: mesh.authority.root_spki(),
        device: &mesh.device,
        credential: mesh.credential.as_bytes(),
    }
    .publish(NOW, NOW + 30_000, rows, None)
    .unwrap();
    (
        address,
        Request::Snapshot {
            v: VERSION,
            id: id(),
            member: base64_encode(mesh.credential.as_bytes()),
            manifest: base64_encode(&doc),
        },
    )
}

async fn publish(f: &Fixture, mesh: &InitializedMesh, client: &mut Client) -> endpoint::Address {
    let (address, request) = snapshot(f, mesh, true);
    assert!(matches!(
        client.call(request).await.unwrap(),
        Outcome::Snapshot { applied, .. } if applied.iter().any(|s| s == TARGET)
    ));
    address
}

async fn list(client: &mut Client) -> Vec<crate::relay::wire::Listed> {
    let Outcome::List { manifests } = client
        .call(Request::List {
            v: VERSION,
            id: id(),
        })
        .await
        .unwrap()
    else {
        panic!("expected list");
    };
    manifests
}

fn device_send(
    root: &[u8],
    device: &DeviceIdentity,
    member: &[u8],
    target: &str,
    message_id: &str,
) -> Request {
    let routing = Routing {
        message_id: message_id.into(),
        expected_recipient_device_id: target.into(),
        to_session: TARGET.into(),
        from_session: None,
        reply_to: None,
        from_mode: "prompting".into(),
        created_at_ms: NOW,
        expires_at_ms: NOW + 10_000,
    };
    Request::Send {
        v: VERSION,
        id: id(),
        submission: Submission::sign(root, device, member, routing, b"opaque").unwrap(),
    }
}

fn endpoint_send(
    root: &[u8],
    sender: &DeviceIdentity,
    member: &[u8],
    address: endpoint::Address,
    message_id: &str,
) -> Request {
    let route = endpoint::Route {
        endpoint: address,
        message_id: message_id.into(),
        from: None,
        created_at_ms: NOW,
        expires_at_ms: NOW + 10_000,
    };
    Request::PlaintextEndpointSubmit {
        v: VERSION,
        id: id(),
        submission: endpoint::Submission::sign(root, sender, member, route, "plaintext".into())
            .unwrap(),
    }
}

#[tokio::test]
async fn policy_plaintext_endpoints_are_disabled_by_default() {
    timeout(TEST_LIMIT, async {
        let (temp, mesh) = Fixture::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let mut tenants = EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        let f = Fixture::start_with_options(temp, mesh, vec![root.clone()],
            RelayPolicy::new(MemberAuthenticator, InNetwork, tenants), serve::Options::default()).await;
        let mesh = &f.mesh;
        let member = mesh.credential.as_bytes();
        let mut client = connect(&f, &root, &mesh.device, member).await;
        let (address, request) = snapshot(&f, mesh, true);
        assert!(matches!(client.call(request).await.unwrap(),
            Outcome::Error { code, .. } if code == "invalid_argument"));
        assert!(list(&mut client).await.is_empty());
        assert!(matches!(client.call(endpoint_send(&root, &mesh.device, member, address.clone(), "off")).await.unwrap(),
            Outcome::Error { code, .. } if code == "not_found"));
        assert!(matches!(client.call(Request::EndpointClaim { v: VERSION, id: id() }).await.unwrap(),
            Outcome::EndpointClaimed { item: None }));
        assert!(matches!(client.call(snapshot(&f, mesh, false).1).await.unwrap(), Outcome::Snapshot { .. }));
        assert_eq!(list(&mut client).await.len(), 1);
        assert!(matches!(client.call(device_send(&root, &mesh.device, member, &address.owner, "encrypted")).await.unwrap(),
            Outcome::Accepted { .. }));
        f.stop().await;
    }).await.unwrap();
}

#[derive(Clone, Copy)]
enum AdmissionMode {
    ResolverError,
    Inactive,
    InvalidTenant,
    AuthError,
    AuthDenied,
    WrongTenant,
    ReusePrincipal,
    Allow,
}

#[derive(Clone)]
struct AdmissionControl(Arc<SyncMutex<(AdmissionMode, Option<Principal>)>>);

impl AdmissionControl {
    fn set(&self, mode: AdmissionMode) {
        self.0.lock().unwrap().0 = mode;
    }
}

impl TenantResolver for AdmissionControl {
    fn active_tenant(&self, _: &str) -> Result<Option<String>, PolicyError> {
        match self.0.lock().unwrap().0 {
            AdmissionMode::ResolverError => Err(PolicyError),
            AdmissionMode::Inactive => Ok(None),
            AdmissionMode::InvalidTenant => Ok(Some("bad/tenant".into())),
            _ => Ok(Some("shared-name".into())),
        }
    }
}

impl Authenticator for AdmissionControl {
    fn authenticate(
        &self,
        verified: &VerifiedAdmission,
        tenant: &str,
    ) -> Result<Option<Principal>, PolicyError> {
        let mut control = self.0.lock().unwrap();
        match control.0 {
            AdmissionMode::AuthError => Err(PolicyError),
            AdmissionMode::AuthDenied => Ok(None),
            AdmissionMode::WrongTenant => MemberAuthenticator.authenticate(verified, "other"),
            AdmissionMode::ReusePrincipal => Ok(control.1.clone()),
            _ => {
                let result = MemberAuthenticator.authenticate(verified, tenant)?;
                control.1.clone_from(&result);
                Ok(result)
            }
        }
    }
}

#[tokio::test]
async fn policy_admission_denials_and_errors_fail_closed_before_store() {
    timeout(TEST_LIMIT, async {
        use AdmissionMode::*;
        let (temp, mesh) = Fixture::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let foreign =
            RootAuthority::init(&temp.0.join("foreign"), "foreign", NOW, VALIDITY).unwrap();
        let foreign_root = foreign.authority.root_spki().to_vec();
        let control = AdmissionControl(Arc::new(SyncMutex::new((ResolverError, None))));
        let mut f = Fixture::start_with(
            temp,
            mesh,
            vec![root.clone(), foreign_root.clone()],
            RelayPolicy::new(control.clone(), InNetwork, control.clone()),
        )
        .await;
        for mode in [
            ResolverError,
            Inactive,
            InvalidTenant,
            AuthError,
            AuthDenied,
            WrongTenant,
        ] {
            control.set(mode);
            let mut ws = f.dial(&f.mesh.device, f.pin).await.unwrap();
            ws.send(text(hello(&f.root(), f.mesh.credential.as_bytes())))
                .await
                .unwrap();
            generic_close(&mut ws, 1008, "unauthenticated").await;
            assert_eq!(f.lease_rows(), 0);
        }
        control.set(Allow);
        let (other, member) = delivery_wire::add_member(&mut f, "other-principal");
        // Save an authentic principal, then try to replay it for another device.
        let mut ca = connect(&f, &root, &f.mesh.device, f.mesh.credential.as_bytes()).await;
        control.set(ReusePrincipal);
        let mut ws = f.dial(&other.device, f.pin).await.unwrap();
        ws.send(text(hello(&f.root(), member.as_bytes())))
            .await
            .unwrap();
        generic_close(&mut ws, 1008, "unauthenticated").await;
        let mut ws = f.dial(&foreign.device, f.pin).await.unwrap();
        ws.send(text(hello(
            &identity::fingerprint(&foreign_root),
            foreign.credential.as_bytes(),
        )))
        .await
        .unwrap();
        generic_close(&mut ws, 1008, "unauthenticated").await;
        assert_eq!(f.lease_rows(), 1);

        // Losing tenant activity while Connect is prepared must not commit a lease.
        control.set(Allow);
        let (arrived, release) = f.faults.connect.arm();
        let mut waiting = f.dial(&other.device, f.pin).await.unwrap();
        waiting
            .send(text(hello(&f.root(), member.as_bytes())))
            .await
            .unwrap();
        arrived.await.unwrap();
        control.set(Inactive);
        release.send(true).unwrap();
        assert!(waiting.next().await.is_none_or(|frame| frame.is_err()));
        assert_eq!(f.lease_rows(), 1);

        for mode in [Inactive, ResolverError] {
            control.set(mode);
            assert!(ca.call(snapshot(&f, &f.mesh, false).1).await.is_err());
            control.set(Allow);
            ca = connect(&f, &root, &f.mesh.device, f.mesh.credential.as_bytes()).await;
            assert!(
                list(&mut ca).await.is_empty(),
                "inactive tenant mutated the directory"
            );
        }
        f.stop().await;
    })
    .await
    .unwrap();
}

struct DenyPair {
    sender: Arc<SyncMutex<String>>,
    target: String,
    hide: Arc<AtomicBool>,
}

impl Authorizer for DenyPair {
    fn allows(&self, actor: &Principal, action: Action<'_>) -> Result<bool, PolicyError> {
        // Resolve denial must hide a signed manifest even if List allows it.
        if matches!(action, Action::List { .. })
            || (matches!(action, Action::Resolve { .. }) && !self.hide.load(Ordering::Relaxed))
        {
            return Ok(true);
        }
        let sender = self.sender.lock().unwrap();
        Ok(
            !(matches!(actor.kind(), PrincipalKind::Device(device) if device == &*sender)
                && action.target_device() == Some(&self.target)),
        )
    }
}

#[tokio::test]
async fn policy_deny_pair_hides_signed_manifest_and_blocks_send() {
    timeout(TEST_LIMIT, async {
        let (temp, mesh) = Fixture::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let target = identity::fingerprint(mesh.device.spki());
        let mut tenants = EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        let sender = Arc::new(SyncMutex::new(String::new()));
        let hide = Arc::new(AtomicBool::new(true));
        let mut f = Fixture::start_with(temp, mesh, vec![root.clone()], RelayPolicy::new(
            MemberAuthenticator, DenyPair { sender: sender.clone(), target: target.clone(), hide: hide.clone() }, tenants,
        )).await;
        let (member, credential) = delivery_wire::add_member(&mut f, "sender-policy");
        *sender.lock().unwrap() = identity::fingerprint(member.device.spki());
        let mut rx = connect(&f, &root, &f.mesh.device, f.mesh.credential.as_bytes()).await;
        let endpoint = publish(&f, &f.mesh, &mut rx).await;
        let mut tx = connect(&f, &root, &member.device, credential.as_bytes()).await;
        let visible = list(&mut tx).await;
        assert!(visible.is_empty());
        let mut directory = Directory::open(&root, &f.temp.0, vec![]).unwrap();
        directory.refresh(visible, NOW).unwrap();
        assert!(directory.resolve(&format!("{TARGET}@{target}"), NOW).is_err());

        let request = device_send(&root, &member.device, credential.as_bytes(), &target, "policy-denied");
        assert!(matches!(tx.call(request).await.unwrap(), Outcome::Error { code, .. } if code == "not_found"));
        hide.store(false, Ordering::Relaxed);
        assert_eq!(list(&mut tx).await.len(), 1);
        let request = device_send(&root, &member.device, credential.as_bytes(), &target, "policy-denied");
        assert!(matches!(tx.call(request).await.unwrap(), Outcome::Error { code, .. } if code == "not_found"));
        let endpoint_request = endpoint_send(&root, &member.device, credential.as_bytes(), endpoint.clone(), "endpoint-denied");
        assert!(matches!(tx.call(endpoint_request).await.unwrap(), Outcome::Error { code, .. } if code == "not_found"));
        *sender.lock().unwrap() = String::new();
        let retry = endpoint_send(&root, &member.device, credential.as_bytes(), endpoint, "endpoint-denied");
        assert!(matches!(tx.call(retry).await.unwrap(), Outcome::EndpointQueued { deduplicated: false, .. }));
        let retry = device_send(&root, &member.device, credential.as_bytes(), &target, "policy-denied");
        assert!(matches!(tx.call(retry).await.unwrap(), Outcome::Accepted { deduplicated: false, .. }));
        f.stop().await;
    }).await.unwrap();
}

struct DenyFirstReceipt;

impl Authorizer for DenyFirstReceipt {
    fn allows(&self, _: &Principal, action: Action<'_>) -> Result<bool, PolicyError> {
        Ok(!matches!(action, Action::Deliver {
            message_id: "first-denied", kind: DeliveryKind::DeviceReceipt, ..
        }))
    }
}

#[tokio::test]
async fn policy_denied_receipt_head_does_not_block_allowed_receipt_or_claim_head() {
    timeout(TEST_LIMIT, async {
        let (temp, mesh) = Fixture::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let mut tenants = EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        let mut f = Fixture::start_with(temp, mesh, vec![root.clone()],
            RelayPolicy::new(MemberAuthenticator, DenyFirstReceipt, tenants)).await;
        let (sender, credential) = delivery_wire::add_member(&mut f, "policy-receipt-sender");
        let mut recipient = connect(&f, &root, &f.mesh.device, f.mesh.credential.as_bytes()).await;
        publish(&f, &f.mesh, &mut recipient).await;
        let mut origin = connect(&f, &root, &sender.device, credential.as_bytes()).await;

        for message_id in ["first-denied", "second-allowed"] {
            assert!(matches!(origin.call(device_send(
                &root, &sender.device, credential.as_bytes(), &f.device(), message_id,
            )).await.unwrap(), Outcome::Accepted { .. }));
            let Push::Deliver(delivery) = recipient.next_push().await.unwrap()
            else { panic!("expected device delivery") };
            let delivery = crate::relay::client::ValidatedDelivery::verify(
                delivery, &root, &f.mesh.device, TARGET, NOW,
            ).unwrap();
            assert_eq!(delivery.routing.message_id, message_id);
            let proof = delivery.binding(&root).sign(
                &f.mesh.device,
                crate::relay::store::recipient_receipt::Status::Delivered,
            ).unwrap();
            assert!(matches!(recipient.call(Request::Receipt {
                v: VERSION,
                id: id(),
                message_id: message_id.into(),
                origin_device_id: identity::fingerprint(sender.device.spki()),
                status: "delivered".into(),
                proof: base64_encode(&proof),
            }).await.unwrap(), Outcome::ReceiptAck { .. }));
        }

        let Push::Receipt(receipt) = origin.next_push().await.unwrap()
        else { panic!("expected allowed receipt") };
        assert_eq!(receipt.message_id, "second-allowed");
        let db = rusqlite::Connection::open(&f.db).unwrap();
        let claimed: bool = db.query_row(
            "SELECT receipt_claim_generation IS NOT NULL FROM message_events
             WHERE message_id='first-denied' AND status='delivered'",
            [], |row| row.get(0),
        ).unwrap();
        assert!(!claimed, "policy-denied receipt was claimed");
        drop(db);
        f.stop().await;
    }).await.unwrap();
}

struct DenyFirstEndpoint;

impl Authorizer for DenyFirstEndpoint {
    fn allows(&self, _: &Principal, action: Action<'_>) -> Result<bool, PolicyError> {
        Ok(!matches!(action, Action::Deliver {
            message_id: "first-denied", kind: DeliveryKind::Endpoint, ..
        }))
    }
}

#[tokio::test]
async fn policy_denied_endpoint_head_does_not_block_allowed_endpoint_or_claim_head() {
    timeout(TEST_LIMIT, async {
        let (temp, mesh) = Fixture::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let mut tenants = EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        let mut f = Fixture::start_with(temp, mesh, vec![root.clone()],
            RelayPolicy::new(MemberAuthenticator, DenyFirstEndpoint, tenants)).await;
        let (sender, credential) = delivery_wire::add_member(&mut f, "policy-endpoint-sender");
        let mut owner = connect(&f, &root, &f.mesh.device, f.mesh.credential.as_bytes()).await;
        let owner_id = f.device();
        let denied = endpoint::Address {
            id: "webhook/denied".into(), owner: owner_id.clone(), generation: uuid::Uuid::new_v4(),
        };
        let allowed = endpoint::Address {
            id: "webhook/allowed".into(), owner: owner_id, generation: uuid::Uuid::new_v4(),
        };
        let state = f.temp.0.join("policy-endpoint-pair");
        std::fs::create_dir_all(&state).unwrap();
        let doc = Publisher {
            state: &state,
            root: f.mesh.authority.root_spki(),
            device: &f.mesh.device,
            credential: f.mesh.credential.as_bytes(),
        }.publish(NOW, NOW + 30_000, vec![
            Row { id: TARGET.into(), name: None, harness: "pi".into(), cwd: None,
                plaintext: None, endpoint: None },
            manifest::endpoint_row(denied.clone(), "machine"),
            manifest::endpoint_row(allowed.clone(), "machine"),
        ], None).unwrap();
        assert!(matches!(owner.call(Request::Snapshot {
            v: VERSION, id: id(), member: base64_encode(f.mesh.credential.as_bytes()),
            manifest: base64_encode(&doc),
        }).await.unwrap(), Outcome::Snapshot { .. }));
        let mut origin = connect(&f, &root, &sender.device, credential.as_bytes()).await;
        assert!(matches!(origin.call(endpoint_send(&root, &sender.device, credential.as_bytes(), denied, "first-denied")).await.unwrap(),
            Outcome::EndpointQueued { .. }));
        assert!(matches!(origin.call(endpoint_send(&root, &sender.device, credential.as_bytes(), allowed, "second-allowed")).await.unwrap(),
            Outcome::EndpointQueued { .. }));

        let Outcome::EndpointClaimed { item: Some(item) } = owner.call(Request::EndpointClaim {
            v: VERSION, id: id(),
        }).await.unwrap() else { panic!("expected allowed endpoint item") };
        assert_eq!(item.claim.message_id, "second-allowed");
        let db = rusqlite::Connection::open(&f.db).unwrap();
        let claimed: bool = db.query_row(
            "SELECT claim_generation IS NOT NULL FROM endpoint_inbox WHERE message_id='first-denied'",
            [], |row| row.get(0),
        ).unwrap();
        assert!(!claimed, "policy-denied endpoint item was claimed");
        drop(db);
        f.stop().await;
    }).await.unwrap();
}

struct DenyFirstDelivery;

impl Authorizer for DenyFirstDelivery {
    fn allows(&self, _: &Principal, action: Action<'_>) -> Result<bool, PolicyError> {
        Ok(!matches!(action, Action::Deliver {
            message_id: "first-denied", kind: DeliveryKind::Device, ..
        }))
    }
}

#[tokio::test]
async fn policy_denied_queue_head_does_not_block_the_next_message_or_accept_the_head() {
    timeout(TEST_LIMIT, async {
        let (temp, mesh) = Fixture::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let mut tenants = EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        let mut f = Fixture::start_with(temp, mesh, vec![root.clone()],
            RelayPolicy::new(MemberAuthenticator, DenyFirstDelivery, tenants)).await;
        let (sender, credential) = delivery_wire::add_member(&mut f, "policy-queue-sender");
        let mut recipient = connect(&f, &root, &f.mesh.device, f.mesh.credential.as_bytes()).await;
        publish(&f, &f.mesh, &mut recipient).await;
        drop(recipient);
        timeout(TEST_LIMIT, async {
            loop {
                let online: i64 = rusqlite::Connection::open(&f.db).unwrap().query_row(
                    "SELECT online FROM sessions WHERE session_id = ?1", [TARGET], |row| row.get(0),
                ).unwrap();
                if online == 0 { break }
                tokio::task::yield_now().await;
            }
        }).await.unwrap();

        let mut origin = connect(&f, &root, &sender.device, credential.as_bytes()).await;
        for message_id in ["first-denied", "second-allowed"] {
            assert!(matches!(origin.call(device_send(
                &root, &sender.device, credential.as_bytes(), &f.device(), message_id,
            )).await.unwrap(), Outcome::Accepted { status, .. } if status == "queued"));
        }

        let mut recipient = connect(&f, &root, &f.mesh.device, f.mesh.credential.as_bytes()).await;
        publish(&f, &f.mesh, &mut recipient).await;
        let Push::Deliver(delivery) = timeout(TEST_LIMIT, recipient.next_push()).await.unwrap().unwrap()
        else { panic!("expected allowed delivery") };
        assert_eq!(delivery.routing.message_id, "second-allowed");

        let db = rusqlite::Connection::open(&f.db).unwrap();
        let states: Vec<(String, String, bool)> = db.prepare(
            "SELECT message_id, status, delivery_claim_generation IS NOT NULL
             FROM messages ORDER BY created_at_ms, message_id",
        ).unwrap().query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap()
            .map(Result::unwrap).collect();
        assert_eq!(states, [
            ("first-denied".into(), "queued".into(), false),
            ("second-allowed".into(), "accepted".into(), true),
        ]);
        drop(db);
        drop(origin);
        drop(recipient);
        f.stop().await;
    }).await.unwrap();
}

struct DynamicDeliveryGate {
    allow: Arc<AtomicBool>,
    checks: Arc<AtomicU64>,
}

impl Authorizer for DynamicDeliveryGate {
    fn allows(&self, _: &Principal, action: Action<'_>) -> Result<bool, PolicyError> {
        if matches!(action, Action::Deliver { kind: DeliveryKind::Device, .. }) {
            self.checks.fetch_add(1, Ordering::Relaxed);
            return Ok(self.allow.load(Ordering::Relaxed));
        }
        Ok(true)
    }
}

#[tokio::test]
async fn policy_all_denied_delivery_scan_backs_off_and_rechecks_dynamic_policy() {
    timeout(TEST_LIMIT, async {
        let (temp, mesh) = Fixture::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let mut tenants = EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        let allow = Arc::new(AtomicBool::new(false));
        let checks = Arc::new(AtomicU64::new(0));
        let mut f = Fixture::start_with(temp, mesh, vec![root.clone()], RelayPolicy::new(
            MemberAuthenticator,
            DynamicDeliveryGate { allow: allow.clone(), checks: checks.clone() },
            tenants,
        )).await;
        let (sender, credential) = delivery_wire::add_member(&mut f, "policy-backoff-sender");
        let mut recipient = connect(&f, &root, &f.mesh.device, f.mesh.credential.as_bytes()).await;
        publish(&f, &f.mesh, &mut recipient).await;
        drop(recipient);
        timeout(TEST_LIMIT, async {
            loop {
                let online: i64 = rusqlite::Connection::open(&f.db).unwrap().query_row(
                    "SELECT online FROM sessions WHERE session_id = ?1", [TARGET], |row| row.get(0),
                ).unwrap();
                if online == 0 { break }
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        let mut origin = connect(&f, &root, &sender.device, credential.as_bytes()).await;
        for index in 0..65 {
            let message_id = format!("denied-{index:03}");
            assert!(matches!(origin.call(device_send(
                &root, &sender.device, credential.as_bytes(), &f.device(), &message_id,
            )).await.unwrap(), Outcome::Accepted { status, .. } if status == "queued"));
        }
        let mut recipient = connect(&f, &root, &f.mesh.device, f.mesh.credential.as_bytes()).await;
        publish(&f, &f.mesh, &mut recipient).await;
        timeout(Duration::from_secs(2), async {
            while checks.load(Ordering::Relaxed) < 65 {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(checks.load(Ordering::Relaxed) <= 66,
            "all-denied queue was rescanned every poll: {} policy checks", checks.load(Ordering::Relaxed));

        allow.store(true, Ordering::Relaxed);
        let Push::Deliver(delivery) = timeout(Duration::from_secs(3), recipient.next_push()).await.unwrap().unwrap()
        else { panic!("expected delivery after dynamic policy allowance") };
        assert_eq!(delivery.routing.message_id, "denied-000");
        f.stop().await;
    }).await.unwrap();
}

struct GateDeliveries(Arc<AtomicU8>);

impl Authorizer for GateDeliveries {
    fn allows(&self, _: &Principal, action: Action<'_>) -> Result<bool, PolicyError> {
        match action {
            Action::Deliver {
                kind: DeliveryKind::EndpointReceipt,
                ..
            } if self.0.load(Ordering::Relaxed) < 3 => Err(PolicyError),
            Action::Deliver { .. } => match self.0.load(Ordering::Relaxed) {
                0 => Ok(false),
                1 => Err(PolicyError),
                _ => Ok(true),
            },
            _ => Ok(true),
        }
    }
}

#[tokio::test]
async fn policy_delivery_denials_release_claims_without_cross_tenant_delivery_or_ack() {
    timeout(TEST_LIMIT, async {
        let (temp, a) = Fixture::mesh();
        let b = RootAuthority::init(&temp.0.join("foreign"), "machine", NOW, VALIDITY).unwrap();
        let ra = a.authority.root_spki().to_vec();
        let rb = b.authority.root_spki().to_vec();
        let tenants = TwoTenants(identity::fingerprint(&ra), identity::fingerprint(&rb));
        let gate = Arc::new(AtomicU8::new(0));
        let f = Fixture::start_with(temp, a, vec![ra.clone(), rb.clone()],
            RelayPolicy::new(HostedAuth, GateDeliveries(gate.clone()), tenants)).await;
        let a = &f.mesh;
        let member = a.credential.as_bytes();
        let mut ca = connect(&f, &ra, &a.device, member).await;
        let mut cb = connect(&f, &rb, &b.device, b.credential.as_bytes()).await;
        let ep = publish(&f, a, &mut ca).await;
        publish(&f, &b, &mut cb).await;
        let claim = || Request::EndpointClaim { v: VERSION, id: id() };
        let status = || Request::EndpointStatus { v: VERSION, id: id(), message_id: "same".into() };
        assert!(matches!(ca.call(device_send(&ra, &a.device, member, &ep.owner, "same")).await.unwrap(), Outcome::Accepted { .. }));
        assert!(matches!(ca.call(endpoint_send(&ra, &a.device, member, ep, "same")).await.unwrap(), Outcome::EndpointQueued { .. }));
        for decision in [0, 1] {
            gate.store(decision, Ordering::Relaxed);
            assert!(matches!(ca.call(claim()).await.unwrap(), Outcome::EndpointClaimed { item: None }));
            assert!(timeout(Duration::from_millis(300), ca.next_push()).await.is_err());
        }
        gate.store(2, Ordering::Relaxed);
        let Push::Deliver(delivery) = ca.next_push().await.unwrap() else { panic!("expected device delivery") };
        let delivery = crate::relay::client::ValidatedDelivery::verify(delivery, &ra, &a.device, TARGET, NOW).unwrap();
        let device_ack = || Request::Receipt {
            v: VERSION, id: id(), message_id: "same".into(), origin_device_id: f.device(),
            status: "delivered".into(), proof: base64_encode(&delivery.binding(&ra).sign(&a.device,
                crate::relay::store::recipient_receipt::Status::Delivered).unwrap()),
        };
        assert!(matches!(cb.call(device_ack()).await.unwrap(), Outcome::Error { code, .. } if code == "not_found"));
        assert!(matches!(ca.call(device_ack()).await.unwrap(), Outcome::ReceiptAck { .. }));
        assert!(matches!(ca.next_push().await.unwrap(), Push::Receipt(_)));
        assert!(matches!(cb.call(claim()).await.unwrap(), Outcome::EndpointClaimed { item: None }));
        assert!(timeout(Duration::from_millis(300), cb.next_push()).await.is_err());
        let Outcome::EndpointClaimed { item: Some(item) } = ca.call(claim()).await.unwrap() else { panic!("expected endpoint item") };
        let binding = item.submission.verify(&ra, NOW).unwrap().binding();
        let proof = endpoint::Receipt::sign(binding, endpoint::Status::Delivered, &a.device, member).unwrap();
        let ack = || Request::EndpointFinish {
            v: VERSION, id: id(), claim: item.claim.clone(), receipt: Some(proof.clone()), unknown: false,
        };
        assert!(cb.call(ack()).await.is_err());
        assert!(cb.call(Request::List { v: VERSION, id: id() }).await.is_err(),
            "failed cross-tenant endpoint finish did not retire the client");
        cb = connect(&f, &rb, &b.device, b.credential.as_bytes()).await;
        assert!(matches!(ca.call(ack()).await.unwrap(), Outcome::EndpointFinished { .. }));
        let Outcome::Error { code, message } = cb.call(status()).await.unwrap() else { panic!("cross-tenant receipt leaked") };
        assert!(matches!(ca.call(status()).await.unwrap(), Outcome::Error { code: c, message: m } if c == code && m == message));
        gate.store(3, Ordering::Relaxed);
        assert!(matches!(ca.call(status()).await.unwrap(), Outcome::EndpointState { receipt: Some(_), .. }));
        f.stop().await;
    }).await.unwrap();
}

struct TwoTenants(String, String);

impl TenantResolver for TwoTenants {
    fn active_tenant(&self, root: &str) -> Result<Option<String>, PolicyError> {
        Ok(if root == self.0 {
            Some("tenant-a".into())
        } else if root == self.1 {
            Some("tenant-b".into())
        } else {
            None
        })
    }
}

struct HostedAuth;

impl Authenticator for HostedAuth {
    fn authenticate(
        &self,
        verified: &VerifiedAdmission,
        tenant: &str,
    ) -> Result<Option<Principal>, PolicyError> {
        if !tenant.starts_with("tenant-") {
            return Ok(None);
        }
        MemberAuthenticator.authenticate(verified, tenant)
    }
}

struct AllowClaims(Arc<AtomicBool>);

impl Authorizer for AllowClaims {
    fn allows(&self, actor: &Principal, action: Action<'_>) -> Result<bool, PolicyError> {
        Ok(InNetwork.allows(actor, action)?
            && (!matches!(action, Action::ClaimEndpointInbox) || self.0.load(Ordering::Relaxed)))
    }
}

#[tokio::test]
async fn policy_custom_tenants_isolate_directory_send_and_inbox() {
    timeout(TEST_LIMIT, async {
        let (temp, a) = Fixture::mesh();
        let b = RootAuthority::init(&temp.0.join("foreign"), "machine", NOW, VALIDITY).unwrap();
        let ra = a.authority.root_spki().to_vec();
        let rb = b.authority.root_spki().to_vec();
        let roots = TwoTenants(identity::fingerprint(&ra), identity::fingerprint(&rb));
        let claims = Arc::new(AtomicBool::new(false));
        let f = Fixture::start_with(temp, a, vec![ra.clone(), rb.clone()],
            RelayPolicy::new(HostedAuth, AllowClaims(claims.clone()), roots)).await;
        let a = &f.mesh;
        let mut ca = connect(&f, &ra, &a.device, a.credential.as_bytes()).await;
        let mut cb = connect(&f, &rb, &b.device, b.credential.as_bytes()).await;
        let ep_a = publish(&f, a, &mut ca).await;
        let ep_b = publish(&f, &b, &mut cb).await;
        assert_eq!(list(&mut ca).await.len(), 1);
        assert_eq!(list(&mut cb).await.len(), 1);
        let cross = device_send(&ra, &a.device, a.credential.as_bytes(), &ep_b.owner, "cross");
        assert!(matches!(ca.call(cross).await.unwrap(), Outcome::Error { code, .. } if code == "not_found"));
        let local = device_send(&ra, &a.device, a.credential.as_bytes(), &ep_a.owner, "local");
        assert!(matches!(ca.call(local).await.unwrap(), Outcome::Accepted { .. }));
        let member = a.credential.as_bytes();
        assert!(matches!(ca.call(endpoint_send(&ra, &a.device, member, ep_b, "cross")).await.unwrap(),
            Outcome::Error { code, .. } if code == "not_found"));
        assert!(matches!(ca.call(endpoint_send(&ra, &a.device, member, ep_a, "own")).await.unwrap(), Outcome::EndpointQueued { .. }));
        assert!(matches!(ca.call(Request::EndpointClaim { v: VERSION, id: id() }).await.unwrap(),
            Outcome::EndpointClaimed { item: None }));
        claims.store(true, Ordering::Relaxed);
        assert!(matches!(cb.call(Request::EndpointClaim { v: VERSION, id: id() }).await.unwrap(),
            Outcome::EndpointClaimed { item: None }));
        let Outcome::EndpointClaimed { item: Some(item) } =
            ca.call(Request::EndpointClaim { v: VERSION, id: id() }).await.unwrap()
        else { panic!("expected same-tenant claim") };
        assert_eq!(item.claim.message_id, "own");
        let binding = item.submission.verify(&ra, NOW).unwrap().binding();
        let receipt = endpoint::Receipt::sign(binding, endpoint::Status::Delivered, &a.device, member).unwrap();
        assert!(matches!(ca.call(Request::EndpointFinish {
            v: VERSION, id: id(), claim: item.claim, receipt: Some(receipt), unknown: false,
        }).await.unwrap(), Outcome::EndpointFinished {}));
        f.stop().await;
    }).await.unwrap();
}
