//! The bridge removes ledger records that have outlived their retention on
//! its own clock, with no relay link to do it.
use crate::{
    clock::Clock,
    intercom::{
        self,
        config::{Config, Endpoint},
        localrpc,
        prekey::QUEUE_TTL_MS,
    },
    relay::{endpoint::ingress::LIFETIME_MS, tests::TempDir},
};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const NOW: u64 = 1_000_000;
const HOUR: u64 = 60 * 60 * 1000;
const DAY: u64 = 24 * HOUR;
const LIMIT: Duration = Duration::from_secs(10);
const SECRET: &str = "configured-test-secret";
const TARGET: &str = "pi/target";
/// The longest path a Unix socket can have on macOS, where `sun_path` holds
/// 104 bytes with its terminator. Linux takes four more.
const SOCKET_PATH_MAX: usize = 103;
/// The length of a macOS `$TMPDIR`, `/var/folders/<2>/<30>/T/`. A Linux
/// one is shorter, and would hide a path that is too long there.
const MACOS_TEMP_DIR: usize = 49;

/// A machine that takes webhook posts and has no relay configured.
struct Machine {
    _dir: TempDir,
    cfg: Config,
    clock: Clock,
}

impl Machine {
    fn new() -> Self {
        let dir = TempDir::new();
        // The socket has a short directory of its own, which the bridge
        // makes private to this user: under the state directory its path
        // would be too long for macOS.
        let name = uuid::Uuid::new_v4().simple().to_string();
        let sock = std::env::temp_dir()
            .join(format!("gc-{}", &name[..8]))
            .join("s.sock");
        // The bridge binds at `<directory>/.<8 characters>/s` and links
        // that into place (`localrpc::bind_private`).
        let staging = sock.with_file_name(".00000000").join("s");
        for path in [&sock, &staging] {
            let below = path.strip_prefix(std::env::temp_dir()).unwrap();
            let here = path.as_os_str().len();
            let on_macos = MACOS_TEMP_DIR + below.as_os_str().len();
            assert!(
                here.max(on_macos) <= SOCKET_PATH_MAX,
                "{} is {here} bytes here and {on_macos} under a macOS temporary directory: \
                 a Unix socket path holds {SOCKET_PATH_MAX}",
                path.display()
            );
        }
        let cfg = Config {
            sock,
            state_dir: dir.0.join("state"),
            endpoints: vec![Endpoint {
                name: "alerts".into(),
                url: "http://127.0.0.1:9/hook".into(),
                secret: SECRET.into(),
                auth: "hmac".into(),
                relay_plaintext: false,
            }],
            ..Config::default()
        };
        assert!(cfg.relay.is_none());
        let clock = Clock::manual_for_test();
        clock.resume_at(NOW);
        Self {
            _dir: dir,
            cfg,
            clock,
        }
    }

    async fn start(&self) -> intercom::Running {
        intercom::start(self.cfg.clone(), self.clock.clone())
            .await
            .unwrap()
    }

    /// A webhook posts into a session of this machine. The message expires
    /// `LIFETIME_MS` from now. The session is gone again before this
    /// returns: while one is registered, a step of the clock makes the
    /// bridge start its alias helper from the running executable, which in
    /// a unit test is the test binary.
    async fn post(&self, bridge: &intercom::Running) -> Value {
        let mut session = BufReader::new(
            tokio::net::UnixStream::connect(&self.cfg.sock)
                .await
                .unwrap(),
        );
        let register = json!({"op":"register","id":"register","session":{"id":TARGET}});
        session
            .get_mut()
            .write_all(format!("{register}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let mut line = String::new();
            assert_ne!(session.read_line(&mut line).await.unwrap(), 0);
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == "register" {
                assert_eq!(reply["ok"], true, "{reply}");
                break;
            }
        }
        let posted = localrpc::call_raw(
            &self.cfg,
            json!({"op":"endpoint_ingress","endpoint":"webhook/alerts","secret":SECRET,
                "to":TARGET,"body":"alert"}),
        )
        .await
        .unwrap();
        assert!(posted["message_id"].is_string(), "{posted}");
        assert_eq!(posted["status"], "delivered", "{posted}");
        drop(session);
        let registered = || {
            bridge
                .runtime
                .state
                .lock()
                .unwrap()
                .sessions
                .contains_key(TARGET)
        };
        let left = tokio::time::timeout(LIMIT, async {
            while registered() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(left.is_ok(), "the session stayed registered");
        posted
    }

    /// What `pi-famulus message <id>` is answered with.
    async fn message(&self, posted: &Value) -> Value {
        localrpc::call_raw(
            &self.cfg,
            json!({"op":"message_status","message_id":posted["message_id"]}),
        )
        .await
        .unwrap()
    }

    /// The record still answers, with the status it was posted with. The
    /// CLI takes an answer without `updated_at` as an unknown message id.
    async fn answers(&self, posted: &Value) -> bool {
        let answer = self.message(posted).await;
        answer["updated_at"].is_u64() && answer["status"] == posted["status"]
    }

    fn recorded(&self, posted: &Value) -> bool {
        self.ledger()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM endpoint_ingress WHERE id=?1)",
                [posted["message_id"].as_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// A second connection to the ledger file, as an outside reader has.
    fn ledger(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.cfg.state_dir.join("mesh/device-ingress.sqlite3")).unwrap()
    }

    /// The hourly collection is asleep on the bridge's clock: no pass is
    /// running, and a step from here cannot fall between two of its sleeps.
    async fn settled(&self) {
        let clock = self.clock.manual().unwrap();
        let asleep = || {
            clock
                .status()
                .pending
                .iter()
                .any(|timer| timer.label == "intercom_ledger_collect" && timer.due_in_ms > 0)
        };
        let waited = tokio::time::timeout(LIMIT, async {
            while !asleep() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(
            waited.is_ok(),
            "the bridge has no ledger collection asleep on its clock: {:?}",
            clock.status().pending
        );
    }

    /// Lets `ms` go by on the bridge's clock, and waits out every
    /// collection that makes due.
    async fn elapse(&self, ms: u64) {
        self.settled().await;
        self.clock.manual().unwrap().advance(ms);
        self.settled().await;
    }

    /// The largest forward jump of the clock the ledger has recorded.
    fn recorded_jump(&self) -> u64 {
        self.ledger()
            .query_row("SELECT forward_jump FROM meta", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap() as u64
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.cfg.sock.parent().unwrap());
    }
}

#[tokio::test]
async fn a_bridge_with_no_relay_removes_endpoint_records_seven_days_after_they_expire() {
    let machine = Machine::new();
    let bridge = machine.start().await;
    let old = machine.post(&bridge).await;
    machine.elapse(DAY).await;
    let young = machine.post(&bridge).await;

    // The last millisecond of the old record's seven days.
    machine.elapse(LIFETIME_MS + QUEUE_TTL_MS - DAY - 1).await;
    assert!(machine.recorded(&old) && machine.recorded(&young));
    assert!(
        machine.answers(&old).await,
        "a record inside its retention stopped answering"
    );

    // The collection that follows is at most an hour away.
    machine.elapse(HOUR).await;
    assert!(
        !machine.recorded(&old),
        "an hour past its retention the record is still on disk"
    );
    assert!(machine.message(&old).await.get("updated_at").is_none());
    assert!(
        machine.recorded(&young),
        "a record inside its retention was removed"
    );
    assert!(machine.answers(&young).await);

    machine.elapse(DAY).await;
    assert!(!machine.recorded(&young));
    bridge.shutdown().await;
}

#[tokio::test]
async fn a_restarted_bridge_removes_what_expired_while_it_was_down_and_keeps_the_rest() {
    let machine = Machine::new();
    let bridge = machine.start().await;
    let old = machine.post(&bridge).await;
    machine.clock.manual().unwrap().advance(HOUR / 2);
    let young = machine.post(&bridge).await;
    bridge.shutdown().await;

    // Down until the old record's seven days are over, to the millisecond.
    machine
        .clock
        .manual()
        .unwrap()
        .advance(LIFETIME_MS + QUEUE_TTL_MS - HOUR / 2);
    let bridge = machine.start().await;
    let removed = tokio::time::timeout(LIMIT, async {
        while machine.recorded(&old) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        removed.is_ok(),
        "the bridge started with a record past its retention and left it on disk"
    );
    assert!(machine.message(&old).await.get("updated_at").is_none());
    assert!(
        machine.recorded(&young),
        "a restart removed a record inside its retention"
    );
    assert!(
        machine.answers(&young).await,
        "a record inside its retention did not answer after a restart"
    );
    bridge.shutdown().await;

    // Another restart finds the same: nothing came back and nothing went.
    let bridge = machine.start().await;
    machine.settled().await;
    assert!(!machine.recorded(&old));
    assert!(machine.message(&old).await.get("updated_at").is_none());
    assert!(machine.recorded(&young));
    assert!(machine.answers(&young).await);
    bridge.shutdown().await;
}

#[tokio::test]
async fn one_collection_removes_a_backlog_of_many_batches() {
    let machine = Machine::new();
    let bridge = machine.start().await;
    machine.post(&bridge).await;
    machine
        .ledger()
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1000)
             INSERT INTO endpoint_ingress
             SELECT 'backlog-'||i, 'webhook/alerts', ?1, 'delivered', ?2, 'pi/target' FROM n",
            [(NOW + LIFETIME_MS) as i64, NOW as i64],
        )
        .unwrap();
    machine.elapse(LIFETIME_MS + QUEUE_TTL_MS).await;
    let left: i64 = machine
        .ledger()
        .query_row("SELECT count(*) FROM endpoint_ingress", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(left, 0, "one collection left part of a backlog on disk");
    bridge.shutdown().await;
}

#[tokio::test]
async fn status_reports_a_late_message_as_a_clock_jump_and_a_removal_not() {
    const JUMP: &str = "ingress_floor_forward_jump_ms";
    let machine = Machine::new();
    let bridge = machine.start().await;
    let only = machine.post(&bridge).await;
    // Nothing more happens until the record's seven days are over.
    machine.elapse(LIFETIME_MS + QUEUE_TTL_MS).await;
    assert!(!machine.recorded(&only));
    assert_eq!(
        machine.recorded_jump(),
        0,
        "the quiet week before a removal was recorded as a forward jump of the clock"
    );
    let status = bridge.runtime.status_report().await;
    assert!(status.get(JUMP).is_none(), "{status}");

    // The next message finds the clock ten minutes ahead of the ledger.
    machine.elapse(10 * 60 * 1000).await;
    machine.post(&bridge).await;
    assert_eq!(machine.recorded_jump(), 10 * 60 * 1000);
    let reported = tokio::time::timeout(LIMIT, async {
        while bridge.runtime.status_report().await[JUMP] != 10 * 60 * 1000 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        reported.is_ok(),
        "status did not report a message that found the clock ahead"
    );
    bridge.shutdown().await;
}

#[tokio::test]
async fn a_collection_that_finds_the_ledger_busy_removes_the_record_at_a_later_one() {
    let machine = Machine::new();
    let bridge = machine.start().await;
    let old = machine.post(&bridge).await;
    // Another connection has the file's write lock when the record comes due.
    let writer = machine.ledger();
    writer
        .execute_batch("PRAGMA busy_timeout = 0; BEGIN IMMEDIATE;")
        .unwrap();
    machine.elapse(LIFETIME_MS + QUEUE_TTL_MS).await;
    assert!(
        machine.recorded(&old),
        "the record went while another connection held the write lock"
    );
    assert!(
        machine.answers(&old).await,
        "the bridge stopped answering while its ledger was busy"
    );

    writer.execute_batch("ROLLBACK").unwrap();
    machine.elapse(HOUR).await;
    assert!(
        !machine.recorded(&old),
        "a collection that found the ledger busy was the last one"
    );
    bridge.shutdown().await;
}

#[tokio::test]
async fn a_collection_waiting_for_the_ledger_does_not_hold_up_the_bridge() {
    let machine = Machine::new();
    let bridge = machine.start().await;
    let old = machine.post(&bridge).await;
    machine.settled().await;
    // Something slow has the ledger when the record comes due, for longer
    // than this test waits for anything.
    let rt = bridge.runtime.clone();
    let (entered, held) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || {
        rt.with_ingress(|_| {
            let _ = entered.send(());
            let _ = released.recv_timeout(3 * LIMIT);
        })
        .unwrap();
    });
    held.await.unwrap();
    let clock = machine.clock.manual().unwrap();
    clock.advance(LIFETIME_MS + QUEUE_TTL_MS);
    // The collection has left its sleep and waits for the ledger, while the
    // maintenance loop has gone around and sleeps again.
    let moved_on = tokio::time::timeout(LIMIT, async {
        loop {
            let pending = clock.status().pending;
            let collecting = !pending
                .iter()
                .any(|timer| timer.label == "intercom_ledger_collect");
            let maintained = pending
                .iter()
                .any(|timer| timer.label == "intercom_maintenance" && timer.due_in_ms == 250);
            if collecting && maintained {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        moved_on.is_ok(),
        "a collection waiting for the ledger held up maintenance: {:?}",
        clock.status().pending
    );
    let status = tokio::time::timeout(
        LIMIT,
        localrpc::call_raw(&machine.cfg, json!({"op":"status"})),
    )
    .await
    .expect("a collection waiting for the ledger held up the socket")
    .unwrap();
    assert_eq!(status["ok"], true, "{status}");
    assert!(machine.recorded(&old));

    release.send(()).unwrap();
    holder.await.unwrap();
    machine.settled().await;
    assert!(
        !machine.recorded(&old),
        "the collection did not run once the ledger was free"
    );
    bridge.shutdown().await;
}
