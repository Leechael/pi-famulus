//! The directory revision, and what relays and managers of different ages make
//! of each other.
use super::ohttp_wire::OhttpFixture;
use crate::intercom::mesh::identity::JoinedMesh;
use super::*;
use crate::relay::{
    client::Client,
    http_api,
    manifest::{Publisher, Row},
    policy::{Action, Authorizer, PolicyError, Principal},
    wire::{self, Features, Listed, Outcome, Request, VERSION},
};
use std::sync::atomic::{AtomicBool, Ordering};

const VALID: u64 = 20_000;

pub(super) fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

async fn list(client: &mut Client, revision: Option<&str>) -> Outcome {
    client
        .call(Request::List {
            v: VERSION,
            id: id(),
            revision: revision.map(str::to_owned),
            watch: false,
        })
        .await
        .unwrap()
}

/// A full reply, which must differ from what `held` names.
async fn changed(client: &mut Client, held: &str, what: &str) -> (Vec<Listed>, String) {
    let Outcome::List {
        manifests,
        revision: Some(revision),
    } = list(client, Some(held)).await
    else {
        panic!("{what}: expected a new directory")
    };
    assert_ne!(revision, held, "{what}");
    (manifests, revision)
}

async fn unchanged(client: &mut Client, held: &str) {
    assert!(
        matches!(list(client, Some(held)).await, Outcome::ListUnchanged {}),
        "an idle directory was sent again"
    );
}

pub(super) struct Device {
    mesh: JoinedMesh,
    credential: Vec<u8>,
}

pub(super) fn join(fixture: &mut Fixture, name: &str) -> Device {
    let (mesh, member) = super::delivery_wire::add_member(fixture, name);
    Device {
        mesh,
        credential: member.as_bytes().to_vec(),
    }
}

pub(super) async fn connect(fixture: &Fixture, device: &Device) -> Client {
    Client::connect(
        fixture.addr,
        fixture.pin,
        fixture.mesh.authority.root_spki(),
        &device.mesh.device,
        &device.credential,
    )
    .await
    .unwrap()
}

pub(super) async fn publish(
    fixture: &Fixture,
    client: &mut Client,
    device: &Device,
    name: &str,
    expires: u64,
    sessions: &[&str],
) {
    let rows = sessions
        .iter()
        .map(|id| Row {
            id: (*id).into(),
            name: None,
            harness: "pi".into(),
            cwd: None,
            plaintext: None,
            endpoint: None,
        })
        .collect();
    let manifest = Publisher {
        state: &fixture.temp.0.join(name),
        root: fixture.mesh.authority.root_spki(),
        device: &device.mesh.device,
        credential: &device.credential,
    }
    .publish(NOW, expires, rows, None)
    .unwrap();
    let reply = client
        .call(Request::Snapshot {
            v: VERSION,
            id: id(),
            member: base64_encode(&device.credential),
            manifest: base64_encode(&manifest),
        })
        .await
        .unwrap();
    assert!(matches!(reply, Outcome::Snapshot { .. }));
}

/// Hides every device once told to.
pub(super) struct Hide(pub(super) Arc<AtomicBool>);

impl Authorizer for Hide {
    fn allows(&self, _: &Principal, action: Action<'_>) -> Result<bool, PolicyError> {
        Ok(!matches!(action, Action::Resolve { .. }) || !self.0.load(Ordering::SeqCst))
    }

    fn generation(&self) -> u64 {
        self.0.load(Ordering::SeqCst).into()
    }
}

#[tokio::test]
async fn an_idle_directory_is_answered_unchanged_until_something_in_it_changes() {
    timeout(TEST_LIMIT, async {
        let (temp, mesh) = Fixture::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let mut tenants = crate::relay::policy::EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        let hidden = Arc::new(AtomicBool::new(false));
        let mut fixture = Fixture::start_with(
            temp,
            mesh,
            vec![root],
            crate::relay::policy::RelayPolicy::new(
                crate::relay::policy::MemberAuthenticator,
                Hide(hidden.clone()),
                tenants,
            ),
        )
        .await;
        let a = join(&mut fixture, "a");
        let mut b = join(&mut fixture, "b");
        let mut watcher = connect(&fixture, &a).await;
        assert!(watcher.features().directory_revision);
        publish(&fixture, &mut watcher, &a, "a", NOW + 4 * VALID, &["pi/a"]).await;

        let (rows, first) = changed(&mut watcher, "", "nothing held").await;
        assert_eq!(rows.len(), 1);
        unchanged(&mut watcher, &first).await;
        changed(&mut watcher, "not-a-revision", "unknown revision").await;

        let mut peer = connect(&fixture, &b).await;
        publish(&fixture, &mut peer, &b, "b", NOW + VALID, &["pi/b"]).await;
        let (rows, joined) = changed(&mut watcher, &first, "a device published").await;
        assert_eq!(rows.len(), 2);
        unchanged(&mut watcher, &joined).await;

        publish(&fixture, &mut peer, &b, "b", NOW + VALID, &["pi/b", "pi/c"]).await;
        let (_, sessions) = changed(&mut watcher, &joined, "a new session").await;

        let renewed = fixture
            .mesh
            .authority
            .issue_for(b.mesh.device.spki(), NOW, 2 * VALIDITY)
            .unwrap();
        b.credential = renewed.as_bytes().to_vec();
        drop(peer);
        peer = connect(&fixture, &b).await;
        publish(&fixture, &mut peer, &b, "b", NOW + VALID, &["pi/b", "pi/c"]).await;
        let (_, renewal) = changed(&mut watcher, &sessions, "a renewed credential").await;

        hidden.store(true, Ordering::SeqCst);
        let (rows, hid) = changed(&mut watcher, &renewal, "visibility").await;
        assert!(rows.is_empty());
        unchanged(&mut watcher, &hid).await;
        hidden.store(false, Ordering::SeqCst);
        let (_, shown) = changed(&mut watcher, &hid, "visibility restored").await;

        drop(peer);
        let offline = timeout(TEST_LIMIT, async {
            loop {
                if let Outcome::List {
                    manifests,
                    revision: Some(revision),
                } = list(&mut watcher, Some(&shown)).await
                {
                    break (manifests, revision);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a disconnect did not change the revision");
        assert_eq!(offline.0.len(), 1, "only the watcher is left");

        peer = connect(&fixture, &b).await;
        publish(&fixture, &mut peer, &b, "b", NOW + VALID, &["pi/b"]).await;
        let (_, back) = changed(&mut watcher, &offline.1, "a device returned").await;
        fixture.clock.manual().unwrap().advance(VALID);
        let (rows, _) = changed(&mut watcher, &back, "a manifest expired").await;
        assert_eq!(rows.len(), 1);
        drop(peer);
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[test]
fn a_revision_does_not_outlive_the_relay_process() {
    let rows = vec![Listed {
        manifest: "a".into(),
        member: "b".into(),
        online: vec!["pi/a".into()],
    }];
    let first = wire::revision("one", &rows);
    assert_eq!(first, wire::revision("one", &rows));
    assert_ne!(first, wire::revision("two", &rows));
    assert_ne!(first, wire::revision("one", &[]));
}

#[derive(Clone, Copy, Debug)]
enum Path {
    RpkWs,
    HttpsWs,
    Ohttp,
}

const PATHS: [Path; 3] = [Path::RpkWs, Path::HttpsWs, Path::Ohttp];

enum Relay {
    Socket(Fixture),
    Ohttp(OhttpFixture),
}

impl Relay {
    async fn start(path: Path, legacy: bool) -> (Self, Client) {
        let options = serve::Options {
            legacy,
            heartbeat: Some(Duration::from_millis(500)),
            ..Default::default()
        };
        if let Path::Ohttp = path {
            let fixture =
                OhttpFixture::start_with(options, crate::relay::policy::InNetwork).await;
            let hop = format!("http://{}{}", fixture.addr, http_api::OHTTP_POST_PATH);
            let client = Client::dial_ohttp_for_test(
                &fixture.origin_url(),
                fixture.pin,
                fixture.mesh.authority.root_spki(),
                Arc::new(
                    DeviceIdentity::load(&fixture.temp.0.join("mesh"))
                        .unwrap(),
                ),
                fixture.mesh.credential.as_bytes(),
                false,
                &hop,
                None,
                "poll",
            )
            .await
            .unwrap();
            return (Self::Ohttp(fixture), client);
        }
        let (temp, mesh) = Fixture::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let mut tenants = crate::relay::policy::EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        let policy = crate::relay::policy::RelayPolicy::new(
            crate::relay::policy::MemberAuthenticator,
            crate::relay::policy::InNetwork,
            tenants,
        );
        let fixture = match path {
            Path::RpkWs => {
                Fixture::start_with_options(temp, mesh, vec![root], policy, options).await
            }
            _ => Fixture::start_proxy_with(temp, mesh, vec![root], policy, options).await,
        };
        let client = match path {
            Path::RpkWs => {
                Client::connect(
                    fixture.addr,
                    fixture.pin,
                    fixture.mesh.authority.root_spki(),
                    &fixture.mesh.device,
                    fixture.mesh.credential.as_bytes(),
                )
                .await
                .unwrap()
            }
            _ => Client::dial_proxy_plain(
                fixture.addr,
                fixture.pin,
                fixture.mesh.authority.root_spki(),
                &fixture.mesh.device,
                fixture.mesh.credential.as_bytes(),
                &fixture.addr.to_string(),
            )
            .await
            .unwrap(),
        };
        (Self::Socket(fixture), client)
    }

    async fn stop(self) {
        match self {
            Self::Socket(fixture) => {
                fixture.stop().await;
            }
            Self::Ohttp(fixture) => fixture.stop().await,
        }
    }
}

#[tokio::test]
async fn every_transport_advertises_and_answers_unchanged() {
    for path in PATHS {
        timeout(TEST_LIMIT, async {
            let (relay, mut client) = Relay::start(path, false).await;
            assert!(client.features().directory_revision, "{path:?}");
            assert!(client.features().session_pause, "{path:?}");
            let over_socket = !matches!(path, Path::Ohttp);
            assert_eq!(client.flow_update().is_some(), over_socket, "{path:?}");
            let (_, held) = changed(&mut client, "", "nothing held").await;
            unchanged(&mut client, &held).await;
            // A manager from before the revision names none and gets the reply
            // it always got.
            assert!(
                matches!(
                    list(&mut client, None).await,
                    Outcome::List { revision: None, .. }
                ),
                "{path:?}"
            );
            drop(client);
            relay.stop().await;
        })
        .await
        .unwrap();
    }
}

/// A connection that asks is told the revision, on every transport; one that
/// does not, as an older manager, is told nothing.
#[tokio::test]
async fn only_a_watching_connection_is_told_the_revision() {
    for path in PATHS {
        timeout(TEST_LIMIT, async {
            let (relay, mut client) = Relay::start(path, false).await;
            let (_, held) = changed(&mut client, "", "nothing held").await;
            let told = timeout(Duration::from_millis(1500), client.next_push()).await;
            assert!(told.is_err(), "{path:?}: told without asking");
            let reply = client
                .call(Request::List {
                    v: VERSION,
                    id: id(),
                    revision: Some(held.clone()),
                    watch: true,
                })
                .await
                .unwrap();
            assert!(matches!(reply, Outcome::ListUnchanged {}), "{path:?}");
            let push = timeout(Duration::from_secs(3), client.next_push())
                .await
                .unwrap_or_else(|_| panic!("{path:?}: nothing pushed"))
                .unwrap();
            let wire::Push::Directory(push) = push else {
                panic!("{path:?}: not a directory push")
            };
            assert_eq!(push.revision, held, "{path:?}");
            drop(client);
            relay.stop().await;
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn an_older_relay_is_asked_as_before() {
    for path in PATHS {
        timeout(TEST_LIMIT, async {
            let (relay, mut client) = Relay::start(path, true).await;
            assert_eq!(client.features(), Features::default(), "{path:?}");
            assert!(client.flow_update().is_none(), "{path:?}");
            assert!(matches!(
                list(&mut client, None).await,
                Outcome::List { revision: None, .. }
            ));
            drop(client);
            relay.stop().await;
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn a_list_reply_without_a_revision_has_only_the_old_fields() {
    timeout(TEST_LIMIT, async {
        let fixture = Fixture::start().await;
        let mut ws = fixture.admit().await;
        ws.send(text(json!({"type":"list","v":1,"id":"old"})))
            .await
            .unwrap();
        assert_eq!(
            reply(&mut ws).await,
            json!({"id":"old","rpc_reply":true,"type":"list","manifests":[]})
        );
        drop(ws);
        fixture.stop().await;
    })
    .await
    .unwrap();
}
