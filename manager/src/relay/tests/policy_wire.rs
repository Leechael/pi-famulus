use super::*;
use crate::relay::{
    client::Client,
    directory::Directory,
    endpoint,
    manifest::{self, Publisher, Row},
    policy::{
        Action, Authenticator, Authorizer, EnrolledTenants, InNetwork, MemberAuthenticator,
        Principal, PrincipalKind, RelayPolicy, TenantResolver, VerifiedAdmission,
    },
    submission::{Routing, Submission},
    wire::{Outcome, Request, VERSION},
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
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
    .publish(
        NOW,
        NOW + 30_000,
        rows,
        None,
    )
    .unwrap();
    (address, Request::Snapshot { v: VERSION, id: id(),
        member: base64_encode(mesh.credential.as_bytes()), manifest: base64_encode(&doc) })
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

struct DenyPair {
    sender: Arc<SyncMutex<String>>,
    target: String,
    hide: Arc<AtomicBool>,
}

impl Authorizer for DenyPair {
    fn allows(&self, actor: &Principal, action: Action<'_>) -> bool {
        // Resolve denial must hide a signed manifest even if List allows it.
        if matches!(action, Action::List { .. })
            || (matches!(action, Action::Resolve { .. }) && !self.hide.load(Ordering::Relaxed))
        {
            return true;
        }
        let sender = self.sender.lock().unwrap();
        !(matches!(&actor.kind, PrincipalKind::Device(device) if device == &*sender)
            && action.target_device() == Some(&self.target))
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

struct TwoTenants(String, String);

impl TenantResolver for TwoTenants {
    fn active_tenant(&self, root: &str) -> Option<String> {
        if root == self.0 {
            Some("tenant-a".into())
        } else if root == self.1 {
            Some("tenant-b".into())
        } else {
            None
        }
    }
}

struct HostedAuth;

impl Authenticator for HostedAuth {
    fn authenticate(&self, verified: &VerifiedAdmission, tenant: &str) -> Option<Principal> {
        tenant.starts_with("tenant-").then(|| Principal {
            tenant: tenant.into(),
            root: verified.root().into(),
            kind: PrincipalKind::Device(verified.device().into()),
        })
    }
}

struct AllowClaims(Arc<AtomicBool>);

impl Authorizer for AllowClaims {
    fn allows(&self, actor: &Principal, action: Action<'_>) -> bool {
        InNetwork.allows(actor, action)
            && (!matches!(action, Action::ClaimEndpointInbox) || self.0.load(Ordering::Relaxed))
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
            v: VERSION, id: id(), claim: item.claim, receipt: Some(receipt),
        }).await.unwrap(), Outcome::EndpointFinished {}));
        f.stop().await;
    }).await.unwrap();
}
