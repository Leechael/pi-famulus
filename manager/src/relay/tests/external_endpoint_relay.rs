use super::*;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};

const CHILD: &str = "relay::tests::external_endpoint_relay::endpoint_relay_child";

impl Fixture {
    pub(crate) async fn start_external_endpoint_relay() -> Self {
        let temp = TempDir::new();
        let mesh = RootAuthority::init(&temp.0.join("mesh"), "machine", NOW, VALIDITY).unwrap();
        let bytes = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let pin = identity::mesh_id(relay_key(bytes.as_ref().to_vec()).cert[0].as_ref());
        let db = temp.0.join("relay.sqlite3");
        identity::private_write(&temp.0.join("relay.key"), bytes.as_ref()).unwrap();
        identity::private_write(&temp.0.join("root.spki"), mesh.authority.root_spki()).unwrap();
        let mut child = crate::sys::command_tokio(std::env::current_exe().unwrap())
            .args(["--exact", CHILD, "--ignored", "--nocapture"])
            .env("PI_ENDPOINT_RELAY_TEST_DIRECTORY", &temp.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let child_pid = child.id().expect("endpoint relay child PID unavailable");
        eprintln!("spawned endpoint relay child with PID {child_pid}");
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut printed = Vec::new();
        let ready = timeout(TEST_LIMIT, async {
            loop {
                let mut line = String::new();
                assert_ne!(
                    stdout.read_line(&mut line).await.unwrap(),
                    0,
                    "endpoint relay child {child_pid} exited before readiness"
                );
                if let Some(address) = line.strip_prefix("ENDPOINT_RELAY_READY ") {
                    break address.trim().parse().unwrap();
                }
                printed.push(line);
            }
        })
        .await;
        let addr = ready.unwrap_or_else(|_| {
            panic!(
                "endpoint relay child {child_pid} did not report its address within {TEST_LIMIT:?}; \
                 it printed: {printed:?}"
            )
        });
        let stdin = child.stdin.take().unwrap();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = stopped.await;
            drop(stdin);
            let _stdout = stdout;
            let result = timeout(TEST_LIMIT, child.wait()).await.map_err(|_| {
                std::io::Error::other(format!("endpoint relay child {child_pid} did not stop"))
            })??;
            if !result.success() {
                return Err(std::io::Error::other(format!(
                    "endpoint relay child {child_pid} failed: {result}"
                )));
            }
            Ok(())
        });
        let (_, events) = mpsc::channel(1);
        let clock = Clock::manual_for_test();
        clock.resume_at(NOW);
        Self {
            stop,
            task,
            events,
            accept_faults: mpsc::unbounded_channel().0,
            faults: Arc::new(Faults::default()),
            connect_grant_gate: Arc::default(),
            request_gate: Arc::default(),
            shutdown_gate: Arc::default(),
            write_gate: Arc::default(),
            lists: Default::default(),
            lose_pushes: Default::default(),
            db,
            clock,
            addr,
            pin,
            mesh,
            temp,
        }
    }
}

#[tokio::test]
#[ignore = "separate-process relay launched only by the endpoint E2E test"]
async fn endpoint_relay_child() {
    let Some(dir) = std::env::var_os("PI_ENDPOINT_RELAY_TEST_DIRECTORY").map(PathBuf::from) else {
        return;
    };
    let clock = Clock::manual_for_test();
    clock.resume_at(NOW);
    let store = SqliteStore::open(dir.join("relay.sqlite3"), clock.clone(), Policy::default())
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let key = relay_key(std::fs::read(dir.join("relay.key")).unwrap());
    let root = std::fs::read(dir.join("root.spki")).unwrap();
    let mut tenants = crate::relay::policy::EnrolledTenants::default();
    tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
    let policy = crate::relay::policy::RelayPolicy::new(
        crate::relay::policy::MemberAuthenticator, crate::relay::policy::InNetwork, tenants,
    );
    let (stop, stopped) = oneshot::channel();
    let task = tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let _ = std::io::stdin().read(&mut [0]);
        let _ = stop.send(());
    });
    println!("ENDPOINT_RELAY_READY {}", listener.local_addr().unwrap());
    serve::run(
        listener,
        key,
        (crate::relay::admission::Roots::new(vec![root]).unwrap(), policy),
        store,
        clock,
        (Observer::default(), serve::Options { plaintext_endpoints: true, ..Default::default() }),
        stopped,
    )
    .await
    .unwrap();
    task.await.unwrap();
}
