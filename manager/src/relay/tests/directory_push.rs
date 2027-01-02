//! Pushing the directory revision to a connection that watches it.
use super::directory_revision::{connect, id, join, publish, Hide};
use super::*;
use crate::relay::{
    client::Client,
    wire::{Outcome, Push, Request, VERSION},
};
use std::sync::atomic::{AtomicBool, Ordering};

const PROMPT: Duration = Duration::from_secs(1);
const VALID: u64 = 20_000;

async fn watch(client: &mut Client) -> String {
    let reply = client
        .call(Request::List {
            v: VERSION,
            id: id(),
            revision: Some(String::new()),
            watch: true,
        })
        .await
        .unwrap();
    let Outcome::List {
        revision: Some(revision),
        ..
    } = reply
    else {
        panic!("no revision")
    };
    revision
}

/// The next pushed revision within `time` that differs from `held`.
async fn pushed(client: &mut Client, held: &str, time: Duration) -> Option<String> {
    timeout(time, async {
        loop {
            if let Push::Directory(push) = client.next_push().await.unwrap() {
                if push.revision != held {
                    return push.revision;
                }
            }
        }
    })
    .await
    .ok()
}

/// Pushes, changed or not, that arrive within `time`.
async fn pushes(client: &mut Client, time: Duration) -> usize {
    let mut count = 0;
    let _ = timeout(time, async {
        loop {
            if let Push::Directory(_) = client.next_push().await.unwrap() {
                count += 1;
            }
        }
    })
    .await;
    count
}

async fn start(heartbeat: Duration) -> (Fixture, Arc<AtomicBool>) {
    let (temp, mesh) = Fixture::mesh();
    let root = mesh.authority.root_spki().to_vec();
    let mut tenants = crate::relay::policy::EnrolledTenants::default();
    tenants
        .enroll(&root, crate::intercom::mesh::identity::fingerprint(&root))
        .unwrap();
    let revoked = Arc::new(AtomicBool::new(false));
    let options = serve::Options {
        heartbeat: Some(heartbeat),
        ..Default::default()
    };
    let fixture = Fixture::start_with_options(
        temp,
        mesh,
        vec![root],
        crate::relay::policy::RelayPolicy::new(
            crate::relay::policy::MemberAuthenticator,
            Hide(revoked.clone()),
            tenants,
        ),
        options,
    )
    .await;
    (fixture, revoked)
}

#[tokio::test]
async fn each_change_of_the_directory_is_pushed_promptly() {
    timeout(TEST_LIMIT, async {
        // No heartbeat within the test: every push here is for a change.
        let (mut fixture, revoked) = start(TEST_LIMIT).await;
        let a = join(&mut fixture, "a");
        let b = join(&mut fixture, "b");
        let mut watcher = connect(&fixture, &a).await;
        assert!(watcher.features().directory_push);
        publish(&fixture, &mut watcher, &a, "a", NOW + VALID, &["pi/a"]).await;
        let mut held = watch(&mut watcher).await;
        assert_eq!(pushes(&mut watcher, PROMPT).await, 0, "idle");

        let mut peer = connect(&fixture, &b).await;
        publish(&fixture, &mut peer, &b, "b", NOW + VALID, &["pi/b"]).await;
        held = pushed(&mut watcher, &held, PROMPT).await.expect("a device came");
        // What was pushed is what a list would now carry.
        assert_eq!(watch(&mut watcher).await, held);

        publish(&fixture, &mut peer, &b, "b", NOW + VALID, &["pi/b", "pi/c"]).await;
        held = pushed(&mut watcher, &held, PROMPT).await.expect("a new session");

        // A prekey rotation is a new signed manifest over the same sessions.
        publish(&fixture, &mut peer, &b, "b", NOW + VALID, &["pi/b", "pi/c"]).await;
        held = pushed(&mut watcher, &held, PROMPT).await.expect("a rotation");

        drop(peer);
        held = pushed(&mut watcher, &held, PROMPT).await.expect("a device left");

        revoked.store(true, Ordering::SeqCst);
        pushed(&mut watcher, &held, PROMPT).await.expect("a revocation");
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_lost_push_is_repaired_by_the_heartbeat() {
    timeout(TEST_LIMIT, async {
        let heartbeat = Duration::from_secs(2);
        let (mut fixture, _) = start(heartbeat).await;
        let a = join(&mut fixture, "a");
        let b = join(&mut fixture, "b");
        let mut watcher = connect(&fixture, &a).await;
        let held = watch(&mut watcher).await;
        fixture.lose_pushes.store(1, Ordering::SeqCst);
        let mut peer = connect(&fixture, &b).await;
        publish(&fixture, &mut peer, &b, "b", NOW + VALID, &["pi/b"]).await;
        assert_eq!(pushed(&mut watcher, &held, PROMPT).await, None);
        assert_eq!(fixture.lose_pushes.load(Ordering::SeqCst), 0, "not lost");
        pushed(&mut watcher, &held, heartbeat + PROMPT)
            .await
            .expect("the heartbeat carried nothing");
        // And the heartbeat comes with nothing changed.
        assert!(pushes(&mut watcher, heartbeat + PROMPT).await >= 1);
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_burst_of_reconnects_is_pushed_once_or_twice() {
    timeout(TEST_LIMIT, async {
        let (mut fixture, _) = start(TEST_LIMIT).await;
        let a = join(&mut fixture, "a");
        let peers: Vec<_> = (0..8)
            .map(|index| join(&mut fixture, &format!("burst-{index}")))
            .collect();
        let mut clients = Vec::new();
        for (index, peer) in peers.iter().enumerate() {
            let mut client = connect(&fixture, peer).await;
            let name = format!("burst-{index}");
            publish(&fixture, &mut client, peer, &name, NOW + VALID, &["pi/s"]).await;
            clients.push(client);
        }
        let mut watcher = connect(&fixture, &a).await;
        watch(&mut watcher).await;
        drop(clients);
        let mut clients = Vec::new();
        for peer in &peers {
            clients.push(connect(&fixture, peer).await);
        }
        // Sixteen changes.
        let count = pushes(&mut watcher, 2 * PROMPT).await;
        assert!(count <= 4, "{count} pushes for one burst");
        fixture.stop().await;
    })
    .await
    .unwrap();
}
