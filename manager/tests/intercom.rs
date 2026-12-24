//! Intercom contracts exercise the installed Rust binary: its pi sessions
//! over the manager socket, as the extension holds them, and the CLI's ops
//! over the bridge's own JSONL socket.
#![cfg(unix)]

#[path = "intercom_contracts/cli.rs"]
mod cli_contracts;
#[cfg(feature = "test-clock")]
#[path = "intercom_contracts/clock.rs"]
mod clock_contracts;
#[path = "intercom_contracts/codex_state.rs"]
mod codex_state;
mod common;
#[path = "intercom_contracts/desktop.rs"]
mod desktop;
#[path = "intercom_contracts/dynamic.rs"]
mod dynamic;
#[path = "intercom_contracts/herdr.rs"]
mod herdr;
#[path = "intercom_contracts/mcp_transport.rs"]
mod mcp_transport;
#[path = "intercom_contracts/lifecycle.rs"]
mod lifecycle;
#[path = "intercom_contracts/native.rs"]
mod native;
#[path = "intercom_contracts/pi_port.rs"]
mod pi_port;
#[path = "intercom_contracts/network.rs"]
mod network;
#[path = "intercom_contracts/mesh.rs"]
mod mesh;

use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_pi-famulus");
const TIMEOUT: Duration = Duration::from_secs(8);
/// Wall-clock bound for a reply or frame that needs no daemon time (an RPC
/// response, a relay or native frame the daemon is already sending). It only
/// detects a hang, so it is generous: 8s failed on darwin runners whose cores
/// other test binaries were sharing, and a passing run never waits for it.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
/// Outlasts the 750ms idle settle plus two 250ms maintenance ticks (daemon
/// time: stepped on the manual clock, see `Peer::quiet_for`).
const IDLE_QUIET_MS: u64 = 1500;
/// Past the 750ms idle settle and the maintenance tick that reports it.
const IDLE_SETTLED_MS: u64 = 1000;
/// Outlasts the daemon's 3s relay snapshot, Desktop reconnect and webhook
/// retry cadence (daemon time on the manual clock).
const RESEND_QUIET_MS: u64 = 3500;
/// The legacy fixture's directory snapshot period.
const RELAY_SNAPSHOT_MS: u64 = 3000;
static NEXT_HOME: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    binary: PathBuf,
    root: PathBuf,
    sock: PathBuf,
    child: Option<Child>,
    /// The daemon was started on the manual test clock: its timers move only
    /// when the test advances them, so peers can flush deterministically.
    manual: bool,
    /// The native session scan's timer has been seen (see `maintenance_settled`).
    native_scan_seen: std::sync::atomic::AtomicBool,
    /// Daemon time this fixture has stepped (manual clock), for `deadline`.
    stepped_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

/// A wait budget, the same on both clocks. The condition may take up to
/// `budget` of daemon time and up to `budget` of wall time: the daemon clock
/// is stepped (`Fixture::tick_within`) only while its budget lasts, so a
/// timer longer than the budget never fires, and the wait goes on while
/// either budget has room, so slow hosts (each stepped tick costs real round
/// trips) and real work (processes, I/O) both get their time. A 60s wall
/// backstop ends a wait that can never finish. On the real clock the two
/// budgets are one.
struct Deadline {
    manual: bool,
    stepped: std::sync::Arc<std::sync::atomic::AtomicU64>,
    start_virtual: u64,
    start: Instant,
    budget: Duration,
}

impl Deadline {
    fn alive(&self) -> bool {
        let wall = self.start.elapsed();
        wall < self.budget
            || (self.manual && self.virtual_left() && wall < Duration::from_secs(60))
    }

    /// Daemon time stepped since the deadline was taken (diagnostics).
    fn stepped_ms(&self) -> u64 {
        self.stepped.load(Ordering::Relaxed) - self.start_virtual
    }

    /// Wall time since the deadline was taken (diagnostics).
    fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    fn virtual_left(&self) -> bool {
        self.stepped.load(Ordering::Relaxed) - self.start_virtual < self.budget.as_millis() as u64
    }
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "fic-{}-{}",
            std::process::id(),
            NEXT_HOME.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("config")).unwrap();
        fs::create_dir_all(root.join("claude/sessions")).unwrap();
        fs::create_dir_all(root.join("codex")).unwrap();
        // The daemon refuses a group/world-writable socket directory rather
        // than chmodding it, so the fixture must not depend on the umask.
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let sock = root.join("i.sock");
        let fixture = Self {
            binary: PathBuf::from(BIN),
            root,
            sock,
            child: None,
            manual: false,
            stepped_ms: Default::default(),
            native_scan_seen: Default::default(),
        };
        fixture.config("");
        fixture
    }

    /// Isolate the daemon's executable identity from concurrent Cargo builds.
    /// `replace_binary` also waits for the copied file to become executable.
    fn with_private_binary() -> Self {
        let mut fixture = Self::new();
        let binary = fixture.root.join("pi-famulus");
        common::replace_binary(&binary, std::path::Path::new(BIN));
        fixture.binary = binary;
        fixture
    }

    fn config(&self, extra: &str) {
        fs::write(
            self.root.join("client.toml"),
            format!(
                "local_only = true\nname = 'fixture-host'\nsock = '{}'\nstate_dir = '{}'\n{extra}",
                self.sock.display(),
                self.root.join("state").display()
            ),
        )
        .unwrap();
        self.sync_config();
    }

    /// Translate the fixture's concise TOML into the single runtime JSON file.
    fn sync_config(&self) {
        let text = fs::read_to_string(self.root.join("client.toml")).unwrap();
        let legacy: toml::Value = toml::from_str(&text).unwrap_or_else(|_| toml::Value::String(text.clone()));
        let mut messaging = serde_json::to_value(legacy).unwrap();
        fn camel_keys(value: &mut Value) {
            if let Some(object) = value.as_object_mut() {
                let old = std::mem::take(object);
                for (key, mut value) in old {
                    camel_keys(&mut value);
                    let key = match key.as_str() {
                        "tls_insecure" => "tlsInsecure".into(),
                        "state_dir" => "stateDir".into(),
                        "mcp_listen" => "mcpListen".into(),
                        "mcp_token" => "mcpToken".into(),
                        "mcp_allow_non_loopback" => "mcpAllowNonLoopback".into(),
                        "remote_messages" => "remoteMessages".into(),
                        "local_only" => "localOnly".into(),
                        "event_log_size" => "eventLogSize".into(),
                        "endpoint" => "endpoints".into(),
                        _ => key,
                    };
                    object.insert(key, value);
                }
            } else if let Some(array) = value.as_array_mut() {
                for value in array {
                    camel_keys(value);
                }
            }
        }
        camel_keys(&mut messaging);
        // Fixture daemons stay on loopback: an address of one of the
        // machine's interfaces would be bound, advertised or dialled there.
        let mesh = &messaging["mesh"];
        let peers = mesh["peers"].as_array().into_iter().flatten().map(|peer| &peer["address"]);
        for addr in std::iter::once(&mesh["listen"]).chain(peers) {
            let socket = addr.as_str().and_then(|addr| addr.parse::<std::net::SocketAddr>().ok());
            assert!(
                socket.is_none_or(|socket| socket.ip().is_loopback()),
                "fixture mesh address {addr} is not on loopback"
            );
        }
        let manager = self.root.join("manager");
        fs::create_dir_all(&manager).unwrap();
        fs::write(
            manager.join("config.json"),
            serde_json::to_vec(&json!({"messaging":messaging})).unwrap(),
        )
        .unwrap();
    }

    /// The manager binary with this fixture's isolated environment.
    fn base_command(&self) -> Command {
        self.sync_config();
        let mut command = common::command(&self.binary);
        for key in [
            "XDG_RUNTIME_DIR",
            "CODEX_THREAD_ID",
            "CODEX_APP_SERVER_SOCK",
            "CODEX_APP_SERVER_SOCKET",
            "CODEX_DESKTOP_IPC_SOCK",
            "CODEX_IPC_SOCK",
            "HERDR_SESSION",
        ] {
            command.env_remove(key);
        }
        command
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("CLAUDE_CONFIG_DIR", self.root.join("claude"))
            .env("CODEX_HOME", self.root.join("codex"))
            .env("HERDR_SOCKET_PATH", self.root.join("absent-herdr.sock"))
            .arg("--home")
            .arg(self.root.join("manager"));
        command
    }

    fn command(&self) -> Command {
        self.base_command()
    }

    /// `pi-famulus serve`, which spawns this fixture's manager and keeps it
    /// supervised. Former flags are materialized into the fixture JSON.
    fn spawn_serve(&mut self, args: &[&str], env: &[(&str, &str)]) {
        // Under --features test-clock every daemon runs on the manual clock
        // unless the test chose a clock explicitly: waits bounded by daemon
        // timers are then stepped, never slept.
        let clocked;
        let env = if !env.iter().any(|(k, _)| *k == "PI_FAMULUS_TEST_CLOCK") {
            clocked = Self::with_clock(env);
            clocked.as_slice()
        } else {
            env
        };
        self.note_clock(env);
        let log = fs::File::create(self.root.join("serve.log")).unwrap();
        if !args.is_empty() {
            let path = self.root.join("client.toml");
            let mut values: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            fn set(values: &mut toml::Table, key: &str, value: &str) {
                values.insert(key.into(), toml::Value::String(value.into()));
            }
            let mut args = args.iter();
            while let Some(flag) = args.next() {
                let key = match *flag {
                    "--local-only" => {
                        values.insert("local_only".into(), toml::Value::Boolean(true));
                        continue;
                    }
                    "--mcp-listen" => "mcp_listen",
                    "--mcp-token" => "mcp_token",
                    "--sock" => "sock",
                    "--token" => "token",
                    "--name" => "name",
                    "--remote-messages" => "remote_messages",
                    other => panic!("serve takes no {other}; put it in client.toml"),
                };
                set(&mut values, key, args.next().expect("flag value"));
            }
            fs::write(&path, toml::to_string(&values).unwrap()).unwrap();
        }
        let mut command = self.base_command();
        command.arg("serve").envs(env.iter().copied());
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap();
        self.child = Some(child);
    }

    /// Waits until `serve` holds its lease and a read-only bridge RPC succeeds.
    fn wait_supervised(&mut self) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if self.log().contains("pi-famulus serve: supervising") {
                let response = UnixStream::connect(&self.sock)
                    .and_then(|stream| Peer::new(stream).try_call(json!({"op":"list"}), deadline));
                match response {
                    Ok(response) => {
                        assert_eq!(
                            response["ok"], true,
                            "bridge readiness RPC failed: {response}"
                        );
                        assert!(
                            response["sessions"].is_array(),
                            "invalid bridge list: {response}"
                        );
                        assert!(
                            Instant::now() < deadline,
                            "bridge readiness RPC finished after deadline"
                        );
                        return;
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound
                                | std::io::ErrorKind::ConnectionRefused
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                                | std::io::ErrorKind::BrokenPipe
                                | std::io::ErrorKind::UnexpectedEof
                                | std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(error) => panic!("bridge readiness RPC failed: {error}"),
                }
            }
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                panic!("serve exited {status}: {}", self.log());
            }
            assert!(
                Instant::now() < deadline,
                "manager never became supervised with a bridge: {}{}",
                self.log(),
                self.manager_log()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn manager_log(&self) -> String {
        fs::read_to_string(self.root.join("manager/manager.log")).unwrap_or_default()
    }

    /// The manager process (not `serve`, which only holds the lease).
    fn daemon_pid(&self) -> u32 {
        let raw = fs::read(self.root.join("manager/manager.pid")).expect("manager.pid");
        serde_json::from_slice::<Value>(&raw).unwrap()["pid"].as_u64().unwrap() as u32
    }

    /// Ends `serve`, releasing its lease; the manager keeps running for
    /// whatever else holds it.
    fn release_lease(&mut self) {
        if let Some(mut child) = self.child.take() {
            unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
            child.wait().unwrap();
        }
    }

    /// Wait for `pid` to exit within `budget` of daemon time. Manual clock:
    /// the clock is stepped 250ms at a time while waiting, never past the
    /// budget, so a timer-held exit (shutdown or idle grace) completes, and
    /// one held longer than the budget still fails, as on the real clock.
    fn wait_exit(&self, pid: u32, budget: Duration, why: &str) {
        assert!(self.manual, "wait_exit needs the manual clock");
        let alive = || unsafe { libc::kill(pid as i32, 0) } == 0;
        let mut stepped = 0;
        let deadline = Instant::now() + TIMEOUT;
        while alive() {
            assert!(Instant::now() < deadline, "{why} (stepped {stepped}ms): {}", self.manager_log());
            if stepped < budget.as_millis() as u64 {
                // The socket goes away with the manager; a failed step means it left.
                if let Ok(stream) = UnixStream::connect(self.root.join("manager/manager.sock")) {
                    let mut conn = common::Conn::new(stream);
                    if conn
                        .try_request(json!({"type":"clock_advance","ms":250}), Duration::from_secs(1))
                        .is_some_and(|r| r["ok"] == true)
                    {
                        stepped += 250;
                    }
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Ends `serve` (releasing the lease), then shuts the manager down and
    /// waits for it to exit.
    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
            let deadline = Instant::now() + Duration::from_secs(3);
            while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        let pid = fs::read(self.root.join("manager/manager.pid"))
            .ok()
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
            .and_then(|v| v["pid"].as_u64());
        if let Ok(mut stream) = UnixStream::connect(self.root.join("manager/manager.sock")) {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
            for request in [
                json!({"type":"hello","client_kind":"cli","id":"cleanup-hello"}),
                json!({"type":"shutdown","id":"cleanup-shutdown"}),
            ] {
                if let Ok(raw) = serde_json::to_vec(&request) {
                    let _ = stream.write_all(&(raw.len() as u32).to_be_bytes());
                    let _ = stream.write_all(&raw);
                }
            }
        }
        if let Some(pid) = pid {
            let deadline = Instant::now() + Duration::from_secs(5);
            while unsafe { libc::kill(pid as i32, 0) } == 0 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if unsafe { libc::kill(pid as i32, 0) } == 0 {
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            }
        }
    }

    fn start(&mut self) {
        self.start_with(&[], &[]);
    }

    /// Start the daemon on the test clock: simulated under `--features
    /// test-clock` (the CI suite), real otherwise. Waits bounded by daemon
    /// timers (idle settle, maintenance, Codex cache, idle grace) then use
    /// `let_pass` instead of sleeping.
    /// Record whether a daemon started with `env` runs on the manual clock.
    fn note_clock(&mut self, env: &[(&str, &str)]) {
        if env.iter().any(|(k, v)| *k == "PI_FAMULUS_TEST_CLOCK" && *v == "manual") {
            self.manual = true;
        }
    }

    /// A wait budget in daemon time (see `Deadline`).
    fn deadline(&self, budget: Duration) -> Deadline {
        Deadline {
            manual: self.manual,
            stepped: self.stepped_ms.clone(),
            start_virtual: self.stepped_ms.load(Ordering::Relaxed),
            start: Instant::now(),
            budget,
        }
    }

    /// One polling step while waiting for daemon state under `deadline`: a
    /// 250ms maintenance tick of daemon time on the manual clock while its
    /// budget lasts, otherwise a short real pause.
    fn tick_within(&self, deadline: &Deadline) {
        assert!(self.manual, "tick_within needs the manual clock");
        if deadline.virtual_left() {
            self.let_pass(250);
        } else {
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// `check` holds throughout `ms` of daemon time: run at every stepped
    /// maintenance tick.
    fn during(&self, ms: u64, mut check: impl FnMut()) {
        assert!(self.manual, "during needs the manual clock");
        for _ in 0..ms.div_ceil(250) {
            check();
            self.let_pass(250);
        }
        check();
    }



    fn start_clocked(&mut self) {
        self.start_with(&[], Self::clock_env());
    }

    fn clock_env() -> &'static [(&'static str, &'static str)] {
        &[("PI_FAMULUS_TEST_CLOCK", "manual")]
    }

    fn with_clock<'a>(env: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        env.iter().copied().chain(Self::clock_env().iter().copied()).collect()
    }

    /// Wait until the daemon has finished reacting to the last clock step:
    /// intercom's 250ms maintenance timer is armed again, and the native
    /// session scan, once this fixture has seen it, is armed with time left,
    /// i.e. not mid-scan. A scan takes real time (it probes every registered
    /// socket); stepping while it runs would move daemon time that nothing
    /// is sleeping on, and could use up a wait's budget before the scan that
    /// matters is due.
    fn maintenance_settled(&self) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let state =
                common::clock_request(&self.root.join("manager"), json!({"type":"clock_status"}));
            let pending = state["pending"].as_array().cloned().unwrap_or_default();
            let maintenance = pending
                .iter()
                .any(|t| t["label"] == "intercom_maintenance" && t["due_in_ms"] == 250);
            let scan_armed = pending
                .iter()
                .any(|t| t["label"] == "intercom_native_scan" && t["due_in_ms"].as_u64().unwrap_or(0) > 0);
            if scan_armed {
                self.native_scan_seen.store(true, Ordering::Relaxed);
            }
            if maintenance && (scan_armed || !self.native_scan_seen.load(Ordering::Relaxed)) {
                return;
            }
            assert!(Instant::now() < deadline, "the daemon did not settle after a clock step: {state}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Let at least `ms` of daemon time pass. Manual clock: step it in whole
    /// 250ms maintenance ticks (rounded up, so the maintenance timer stays in
    /// phase), each settled before the next, so every timer due in the window
    /// fires in order.
    fn let_pass(&self, ms: u64) {
        assert!(self.manual, "let_pass needs the manual clock");
        for _ in 0..ms.div_ceil(250) {
            common::clock_request(
                &self.root.join("manager"),
                json!({"type":"clock_advance","ms":250}),
            );
            self.stepped_ms.fetch_add(250, Ordering::Relaxed);
            self.maintenance_settled();
        }
    }

    /// The MCP bearer token the daemon generated because none was configured.
    fn mcp_token(&self) -> String {
        fs::read_to_string(self.root.join("state/mcp-token")).unwrap()
    }

    fn start_with(&mut self, args: &[&str], env: &[(&str, &str)]) {
        self.spawn_serve(args, env);
        self.wait_supervised();
    }

    fn log(&self) -> String {
        fs::read_to_string(self.root.join("serve.log")).unwrap_or_default()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_env(args, &[])
    }

    fn run_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.run_at(args, env, &self.root)
    }

    fn run_at(&self, args: &[&str], env: &[(&str, &str)], cwd: &std::path::Path) -> Output {
        let mut child = self
            .command()
            .current_dir(cwd)
            .args(args)
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if child.try_wait().unwrap().is_some() {
                return child.wait_with_output().unwrap();
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let output = child.wait_with_output().unwrap();
                panic!(
                    "CLI {args:?} timed out: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// A client of the bridge's own socket, as the CLI is: it speaks for no
    /// session.
    fn connect(&self) -> Peer {
        let mut peer = Peer::new(UnixStream::connect(&self.sock).unwrap());
        peer.manual = self.manual;
        peer
    }

    /// The manager connection of pi session `id`'s extension, which has not
    /// registered the session with the bridge yet.
    fn session(&self, id: &str) -> Peer {
        self.session_of(id, std::process::id())
    }

    /// `session`, for a pi process other than this test.
    fn session_of(&self, id: &str, pi_pid: u32) -> Peer {
        let stream = UnixStream::connect(self.root.join("manager/manager.sock")).unwrap();
        let mut peer = Peer::new(stream);
        peer.manual = self.manual;
        let id = id.strip_prefix("pi/").unwrap_or(id);
        let hello = json!({"v":1,"id":"hello","type":"hello","client_kind":"extension","session_id":id,"pi_pid":pi_pid});
        peer.write_frame(&hello);
        let reply = peer.read_frame();
        assert_eq!(reply["id"], "hello", "the manager answered something else first: {reply}");
        assert_eq!(reply["ok"], true, "the manager refused pi session {id}: {reply}");
        peer.session = true;
        peer
    }

    /// A pi session registered with the bridge by its extension, on the
    /// manager connection.
    fn plugin(&self, id: &str, status: &str) -> Peer {
        let mut peer = self.session(id);
        peer.register(id, status, &["read_receipts", "idle_state_v1"]);
        peer
    }

    fn wait_session(&self, id: &str) {
        let deadline = self.deadline(TIMEOUT);
        while !self.sessions().iter().any(|s| s["id"] == id) {
            assert!(
                deadline.alive(),
                "session {id} never became visible: {}",
                self.log()
            );
            self.tick_within(&deadline);
        }
    }
    /// Like `wait_session`, but the row must also report `field == value`.
    /// The herdr overlay can publish a provisional row for a native session
    /// id before the native provider enriches it, so id presence alone
    /// races discovery.
    fn wait_session_field(&self, id: &str, field: &str, value: &str) {
        let deadline = self.deadline(TIMEOUT);
        while !self
            .sessions()
            .iter()
            .any(|s| s["id"] == id && s[field].as_str() == Some(value))
        {
            assert!(
                deadline.alive(),
                "session {id} never reported {field}={value}: {}",
                self.log()
            );
            self.tick_within(&deadline);
        }
    }

    fn sessions(&self) -> Vec<Value> {
        let response = self.connect().ok(json!({"op": "list"}));
        response["sessions"].as_array().cloned().unwrap_or_default()
    }

    fn wait_absent(&self, id: &str) {
        let deadline = self.deadline(TIMEOUT);
        while self.sessions().iter().any(|row| row["id"] == id) {
            assert!(deadline.alive(), "session {id} remains published");
            self.tick_within(&deadline);
        }
    }
}

/// A loopback address whose port no other process is given. A test that
/// needs an address before a daemon binds it (two daemons that name each
/// other as peers, a daemon that comes back where it was, a port nothing
/// listens on) cannot bind a port the system chooses and release it: the
/// port then goes to whoever asks the system next, another test's daemon or
/// any outgoing connection ("Address already in use"). These ports lie below
/// the ones the system hands out (32768 and up on Linux, 49152 and up on
/// macOS), and a lock on one byte per port of a file the user's test
/// processes share (`port_lock_path`), held until this process exits, keeps
/// the others off them.
struct ReservedAddr(std::net::SocketAddr);

impl ReservedAddr {
    fn local_addr(&self) -> std::io::Result<std::net::SocketAddr> {
        Ok(self.0)
    }
}

/// The lock file of the ports `reserve_addr` hands out to user `uid`. It is
/// machine-wide, not under a test process's own temporary root: all the test
/// processes that run at once have to see one file, and each has a root of
/// its own and may have been given another `TMPDIR`. It is per user because
/// a second user can neither write the first one's file nor, where the
/// system protects regular files in `/tmp`, create it anew. Two users can
/// then be handed the same port; `reserve_addr` finds it taken only once
/// the other's daemon listens there.
fn port_lock_path(uid: u32) -> PathBuf {
    PathBuf::from(format!("/tmp/pi-famulus-test-ports-{uid}.lock"))
}

#[test]
fn reserved_ports_are_locked_in_a_file_of_the_users_own() {
    assert_eq!(
        port_lock_path(1000),
        PathBuf::from("/tmp/pi-famulus-test-ports-1000.lock")
    );
    assert_ne!(port_lock_path(1000), port_lock_path(1001));
    let addr = reserve_addr().local_addr().unwrap();
    assert!(addr.ip().is_loopback() && (20_000..30_000).contains(&addr.port()), "{addr}");
    // SAFETY: getuid has no preconditions.
    let own = port_lock_path(unsafe { libc::getuid() });
    assert!(own.exists(), "{} is not the file this process locks", own.display());
}

fn reserve_addr() -> ReservedAddr {
    use std::os::unix::io::AsRawFd;
    const FIRST: u16 = 20_000;
    const PORTS: u16 = 10_000;
    static LOCKS: std::sync::OnceLock<fs::File> = std::sync::OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let locks = LOCKS.get_or_init(|| {
        // SAFETY: getuid has no preconditions.
        let path = port_lock_path(unsafe { libc::getuid() });
        fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .unwrap_or_else(|error| panic!("lock file {}: {error}", path.display()))
    });
    // Each process starts at a place of its own, so few tries meet a lock.
    let start = u64::from(std::process::id()).wrapping_mul(7919);
    for _ in 0..PORTS {
        let next = start.wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed));
        let port = FIRST + (next % u64::from(PORTS)) as u16;
        // SAFETY: an all-zero flock is valid, and the descriptor is open.
        let locked = unsafe {
            let mut lock: libc::flock = std::mem::zeroed();
            lock.l_type = libc::F_WRLCK as _;
            lock.l_whence = libc::SEEK_SET as _;
            lock.l_start = port.into();
            lock.l_len = 1;
            libc::fcntl(locks.as_raw_fd(), libc::F_SETLK, &lock) == 0
        };
        if !locked {
            continue;
        }
        // Something that is not a test may listen in this range.
        if let Ok(free) = std::net::TcpListener::bind(("127.0.0.1", port)) {
            return ReservedAddr(free.local_addr().unwrap());
        }
    }
    panic!("no free port from {FIRST} to {}", FIRST + PORTS - 1);
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop();
        if std::thread::panicking() {
            common::keep_failed_home(&self.root);
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// One connection to a fixture's daemon, in the one shape the contracts are
/// written in: a request is an op object, its answer carries `ok` or an
/// `error` string, and whatever else arrives is a pushed frame with a `type`.
///
/// It is either a client of the bridge's own socket (`Fixture::connect`,
/// JSON lines) or the manager connection of one pi session's extension
/// (`Fixture::session`): there an op travels in an `intercom` request, a
/// pushed frame arrives in an `intercom` event, and any other event the
/// manager sends the session reads as a frame of that event's name.
struct Peer {
    reader: BufReader<UnixStream>,
    /// The connection is a pi session's, on the manager socket.
    session: bool,
    pushed: VecDeque<Value>,
    sequence: u64,
    /// Its daemon runs on the manual clock (see `no_event`).
    manual: bool,
}

impl Peer {
    fn new(stream: UnixStream) -> Self {
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
        Self {
            reader: BufReader::new(stream),
            session: false,
            pushed: VecDeque::new(),
            sequence: 0,
            manual: false,
        }
    }

    fn remaining(deadline: Instant) -> std::io::Result<Duration> {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "intercom RPC deadline expired",
                )
            })
    }

    /// macOS fails setsockopt with EINVAL once the peer has closed, even
    /// with its last reply still buffered. A closed peer cannot make the
    /// next read or write block, so go on and let that call report the
    /// buffered bytes, EOF or EPIPE.
    fn set_timeout(result: std::io::Result<()>) -> std::io::Result<()> {
        match result {
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
            other => other,
        }
    }

    /// Send one request: a JSON line on the bridge's socket, an `intercom`
    /// request frame on a pi session's manager connection.
    fn try_write(&mut self, value: &Value, deadline: Instant) -> std::io::Result<()> {
        if self.session {
            let request = json!({"v":1,"id":value["id"],"type":"intercom","op":value});
            return self.try_write_bytes(&Self::frame(&request), deadline);
        }
        let mut bytes = serde_json::to_vec(value).unwrap();
        bytes.push(b'\n');
        self.try_write_bytes(&bytes, deadline)
    }

    /// A manager protocol frame: a big-endian length, then the JSON.
    fn frame(value: &Value) -> Vec<u8> {
        let body = serde_json::to_vec(value).unwrap();
        let mut bytes = (body.len() as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(&body);
        bytes
    }

    /// Write a manager protocol frame as it is (the hello, a raw request).
    fn write_frame(&mut self, value: &Value) {
        self.try_write_bytes(&Self::frame(value), Instant::now() + RESPONSE_TIMEOUT).unwrap();
    }

    fn try_write_bytes(&mut self, bytes: &[u8], deadline: Instant) -> std::io::Result<()> {
        let mut remaining = bytes;
        while !remaining.is_empty() {
            Self::set_timeout(self.reader.get_mut().set_write_timeout(Some(Self::remaining(deadline)?)))?;
            match self.reader.get_mut().write(remaining) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "intercom socket wrote no request bytes",
                    ));
                }
                Ok(written) => remaining = &remaining[written..],
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Self::remaining(deadline)?;
        Ok(())
    }

    fn write(&mut self, value: &Value) {
        self.try_write(value, Instant::now() + RESPONSE_TIMEOUT).unwrap();
    }

    /// The next answer or pushed frame, in the shape described on `Peer`.
    fn try_read(&mut self, deadline: Instant) -> std::io::Result<Value> {
        if !self.session {
            return self.try_read_line(deadline);
        }
        let mut frame = self.try_read_frame(deadline)?;
        if frame["type"] == "event" {
            return Ok(if frame["event"] == "intercom" {
                frame["frame"].take()
            } else {
                let fields = frame.as_object_mut().unwrap();
                fields.remove("v");
                let event = fields.remove("event").unwrap_or_default();
                fields.insert("type".into(), event);
                frame
            });
        }
        // A refused request carries the manager's `{code, message}`; an op
        // that answered with its own error string is not `ok` on the
        // bridge's socket either.
        let fields = frame.as_object_mut().unwrap();
        fields.remove("v");
        match fields.remove("error") {
            Some(Value::Object(error)) => {
                fields.remove("ok");
                fields.insert("error".into(), error["message"].clone());
                fields.insert("code".into(), error["code"].clone());
            }
            Some(error) => {
                if error.as_str().is_some_and(|error| !error.is_empty()) {
                    fields.remove("ok");
                }
                fields.insert("error".into(), error);
            }
            None => {}
        }
        Ok(frame)
    }

    /// Read one manager protocol frame as it is.
    fn read_frame(&mut self) -> Value {
        self.try_read_frame(Instant::now() + RESPONSE_TIMEOUT)
            .expect("read manager frame before deadline")
    }

    fn try_read_frame(&mut self, deadline: Instant) -> std::io::Result<Value> {
        let mut bytes = Vec::new();
        // The length prefix, then a body of that length.
        let mut wanted = 4;
        let mut prefix = true;
        loop {
            while bytes.len() < wanted {
                Self::set_timeout(self.reader.get_mut().set_read_timeout(Some(Self::remaining(deadline)?)))?;
                let available = match self.reader.fill_buf() {
                    Ok(available) => available,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                };
                if available.is_empty() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "manager closed socket before response",
                    ));
                }
                let consumed = available.len().min(wanted - bytes.len());
                bytes.extend_from_slice(&available[..consumed]);
                self.reader.consume(consumed);
                Self::remaining(deadline)?;
            }
            if !prefix {
                break;
            }
            wanted = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
            bytes.clear();
            prefix = false;
        }
        let frame = serde_json::from_slice(&bytes).map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid manager frame: {error}: {:?}", String::from_utf8_lossy(&bytes)),
            )
        })?;
        Self::remaining(deadline)?;
        Ok(frame)
    }

    fn try_read_line(&mut self, deadline: Instant) -> std::io::Result<Value> {
        let mut line = Vec::new();
        loop {
            Self::set_timeout(self.reader.get_mut().set_read_timeout(Some(Self::remaining(deadline)?)))?;
            let available = match self.reader.fill_buf() {
                Ok(available) => available,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            if available.is_empty() {
                if line.is_empty() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "intercom closed socket before response",
                    ));
                }
                break;
            }
            let newline = available.iter().position(|byte| *byte == b'\n');
            let consumed = newline.map_or(available.len(), |index| index + 1);
            line.extend_from_slice(&available[..consumed]);
            self.reader.consume(consumed);
            Self::remaining(deadline)?;
            if newline.is_some() {
                break;
            }
        }
        let response = serde_json::from_slice(&line).map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "invalid JSONL: {error}: {:?}",
                    String::from_utf8_lossy(&line)
                ),
            )
        })?;
        Self::remaining(deadline)?;
        Ok(response)
    }

    fn read(&mut self) -> Value {
        self.try_read(Instant::now() + RESPONSE_TIMEOUT)
            .expect("read JSONL response before deadline")
    }

    fn try_call(&mut self, mut request: Value, deadline: Instant) -> std::io::Result<Value> {
        self.sequence += 1;
        let id = format!("request-{}", self.sequence);
        request["id"] = json!(id);
        self.try_write(&request, deadline)?;
        loop {
            let response = self.try_read(deadline)?;
            if response["id"] == id {
                Self::remaining(deadline)?;
                return Ok(response);
            }
            assert!(
                response["type"].is_string(),
                "uncorrelated reply: {response}"
            );
            self.pushed.push_back(response);
        }
    }

    fn call(&mut self, request: Value) -> Value {
        self.try_call(request, Instant::now() + RESPONSE_TIMEOUT)
            .expect("intercom RPC response before deadline")
    }

    fn ok(&mut self, request: Value) -> Value {
        let response = self.call(request);
        assert_eq!(response["ok"], true, "RPC failed: {response}");
        response
    }

    fn reject(&mut self, request: Value, fragment: &str) -> Value {
        let response = self.call(request);
        assert_ne!(response["ok"], true, "unexpected RPC success: {response}");
        assert!(
            response["error"]
                .as_str()
                .is_some_and(|s| s.contains(fragment)),
            "wrong error, expected {fragment:?}: {response}"
        );
        response
    }

    fn event(&mut self, kind: &str) -> Value {
        let event = self.pushed.pop_front().unwrap_or_else(|| self.read());
        assert_eq!(event["type"], kind, "unexpected pushed frame: {event}");
        event
    }

    /// `event`, for one that needs daemon time to pass (re-observations,
    /// settles, retries). Manual clock: step 250ms ticks while waiting, at
    /// most `max_ms` of daemon time. Real clock: plain `event`.
    fn event_stepping(&mut self, fixture: &Fixture, kind: &str, max_ms: u64) -> Value {
        assert!(fixture.manual, "event_stepping needs the manual clock");
        let mut stepped = 0;
        while self.pushed.is_empty() {
            // Wait briefly for a frame to start; once it has, read all of it.
            self.reader
                .get_mut()
                .set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();
            match self.reader.fill_buf().map(<[u8]>::len) {
                Ok(buffered) if buffered > 0 => {
                    let frame = self.read();
                    self.pushed.push_back(frame);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    assert!(stepped < max_ms, "no {kind} within {stepped}ms of daemon time");
                    fixture.let_pass(250);
                    stepped += 250;
                }
                other => panic!("peer read failed waiting for {kind}: {other:?}"),
            }
        }
        self.reader.get_mut().set_read_timeout(Some(TIMEOUT)).unwrap();
        self.event(kind)
    }

    /// Block until the next frame has started to arrive, and leave it
    /// unread. The daemon is then still writing a frame too large for the
    /// socket's buffers.
    fn wait_incoming(&mut self) {
        let buffered = self.reader.fill_buf().expect("a frame entered the socket").len();
        assert!(buffered > 0, "the connection closed before a frame arrived");
    }

    /// Nothing has been pushed to this peer. On the manual clock this is a
    /// deterministic flush, not a wait: each connection has one ordered
    /// writer for pushes and replies, so a round trip returns only after
    /// everything already queued for this peer, and no daemon timer can fire
    /// meanwhile. On the real clock, a short window is waited out.
    fn no_event(&mut self) {
        assert!(self.manual, "no_event needs a manual-clock daemon");
        assert!(self.pushed.is_empty(), "unexpected buffered events: {:?}", self.pushed);
        self.ok(json!({"op":"list"}));
        assert!(self.pushed.is_empty(), "unexpected pushed events: {:?}", self.pushed);
    }

    /// Nothing reaches this peer while `ms` of daemon time passes. Manual
    /// clock: the window is stepped (`Fixture::let_pass`), so every timer that
    /// could push fires inside it; then whatever was written is drained.
    /// Real clock: the window is waited out.
    fn quiet_for(&mut self, fixture: &Fixture, ms: u64) {
        fixture.let_pass(ms);
        self.no_event();
    }



    fn register(&mut self, id: &str, status: &str, caps: &[&str]) -> Value {
        let response = self.ok(json!({
            "op": "register", "session": {
                "id": id, "name": format!("name-{id}"), "cwd": "/fixture/project", "pid": std::process::id(),
                "status": status, "caps": caps, "updated_at": 123456789
            }
        }));
        let canonical = if id.starts_with("pi/") {
            id.to_string()
        } else {
            format!("pi/{id}")
        };
        assert_eq!(response["session_id"], canonical);
        response
    }
}

fn assert_cli_ok(output: &Output) {
    assert!(
        output.status.success(),
        "CLI failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn peer_rpc_rejects_buffered_success_after_its_deadline() {
    let (stream, mut server) = UnixStream::pair().unwrap();
    let mut peer = Peer::new(stream);
    writeln!(
        server,
        "{}",
        json!({"id":"request-1","ok":true,"sessions":[]})
    )
    .unwrap();
    assert!(!peer.reader.fill_buf().unwrap().is_empty());
    let expired = Instant::now();
    let result = peer.try_call(json!({"op":"list"}), expired);
    assert!(
        matches!(result, Err(ref error) if error.kind() == std::io::ErrorKind::TimedOut),
        "expired readiness budget accepted buffered success: {result:?}"
    );
}

#[test]
fn a_session_peer_reads_manager_frames_in_the_bridge_socket_shape() {
    use std::io::Read;
    let (client, mut manager) = UnixStream::pair().unwrap();
    let mut peer = Peer::new(client);
    peer.session = true;
    let request = thread::spawn(move || {
        let mut prefix = [0u8; 4];
        manager.read_exact(&mut prefix).unwrap();
        let mut body = vec![0u8; u32::from_be_bytes(prefix) as usize];
        manager.read_exact(&mut body).unwrap();
        let request: Value = serde_json::from_slice(&body).unwrap();
        // A pushed frame split across writes, another event, then answers.
        let deliver = Peer::frame(&json!({"v":1,"type":"event","event":"intercom","frame":{"type":"deliver","body":"hi"}}));
        manager.write_all(&deliver[..7]).unwrap();
        manager.flush().unwrap();
        thread::sleep(Duration::from_millis(20));
        manager.write_all(&deliver[7..]).unwrap();
        for frame in [
            json!({"v":1,"type":"event","event":"intercom_reset"}),
            json!({"v":1,"id":request["id"],"ok":false,"error":{"code":"E_BAD_REQUEST","message":"session not registered"}}),
            json!({"v":1,"id":"request-2","ok":true,"status":"unknown","error":"peer unreachable"}),
            json!({"v":1,"id":"request-3","ok":true,"session_id":"pi/one"}),
        ] {
            manager.write_all(&Peer::frame(&frame)).unwrap();
        }
        (request, manager)
    });
    let refused = peer.reject(json!({"op":"send","to":"pi/two","body":"x"}), "not registered");
    assert_eq!(refused, json!({"id":"request-1","error":"session not registered","code":"E_BAD_REQUEST"}));
    let (request, _manager) = request.join().unwrap();
    assert_eq!(
        request,
        json!({"v":1,"id":"request-1","type":"intercom","op":{"id":"request-1","op":"send","to":"pi/two","body":"x"}})
    );
    assert_eq!(peer.event("deliver")["body"], "hi");
    assert_eq!(peer.event("intercom_reset"), json!({"type":"intercom_reset"}));
    assert_eq!(peer.read(), json!({"id":"request-2","status":"unknown","error":"peer unreachable"}));
    assert_eq!(peer.read(), json!({"id":"request-3","ok":true,"session_id":"pi/one"}));
}

#[test]
fn peer_rpc_deadline_covers_progress_events_and_fragmented_lines() {
    for events in [true, false] {
        let (stream, mut server) = UnixStream::pair().unwrap();
        let mut peer = Peer::new(stream);
        let (started, progress) = std::sync::mpsc::channel();
        let (budget, deadline) = std::sync::mpsc::channel::<Instant>();
        thread::scope(|scope| {
            let writer = scope.spawn(move || {
                server.set_write_timeout(Some(TIMEOUT)).unwrap();
                let chunk = if events {
                    b"{\"type\":\"fixture-progress\"}\n".as_slice()
                } else {
                    b" ".as_slice()
                };
                server.write_all(chunk).unwrap();
                started.send(()).unwrap();
                let deadline = deadline.recv().unwrap();
                // Keep making real I/O progress past the budget, without sleeps.
                while Instant::now() < deadline + Duration::from_millis(50) {
                    if server.write_all(chunk).is_err() {
                        return;
                    }
                }
                let _ = writeln!(
                    server,
                    "{}",
                    json!({"id":"request-1","ok":true,"sessions":[]})
                );
            });
            progress.recv_timeout(TIMEOUT).unwrap();
            let deadline = Instant::now() + Duration::from_millis(50);
            budget.send(deadline).unwrap();
            let result = peer.try_call(json!({"op":"list"}), deadline);
            drop(peer);
            writer.join().unwrap();
            assert!(
                matches!(result, Err(ref error) if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                )),
                "readiness progress extended the absolute deadline (events={events}): {result:?}"
            );
        });
    }
}

#[test]
fn fixture_drop_preserves_failed_logs_but_cleans_successful_homes() {
    const CHILD_MODE: &str = "PI_FAMULUS_FIXTURE_DROP_CHILD";
    const CHILD_HOME: &str = "PI_FAMULUS_FIXTURE_DROP_HOME";
    const LOG: &str = "fixture artifact regression log\n";
    if let Ok(mode) = std::env::var(CHILD_MODE) {
        let fixture = Fixture::new();
        let home = fixture.root.clone();
        fs::write(home.join("serve.log"), LOG).unwrap();
        fs::write(
            std::env::var_os(CHILD_HOME).unwrap(),
            home.to_str().unwrap(),
        )
        .unwrap();
        if mode == "panic" {
            panic!("intentional fixture artifact regression panic");
        }
        assert_eq!(mode, "success");
        drop(fixture);
        assert!(!home.exists(), "successful fixture home was retained");
        return;
    }

    let fixture = Fixture::new();
    for mode in ["success", "panic"] {
        let artifacts = fixture.root.join(format!("{mode}-artifacts"));
        let report = fixture.root.join(format!("{mode}-home"));
        let output = common::command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fixture_drop_preserves_failed_logs_but_cleans_successful_homes",
                "--nocapture",
            ])
            .env(CHILD_MODE, mode)
            .env(CHILD_HOME, &report)
            .env("PI_FAMULUS_TEST_ARTIFACTS", &artifacts)
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            mode == "success",
            "unexpected child outcome: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let home = PathBuf::from(fs::read_to_string(report).unwrap());
        assert!(!home.exists(), "fixture home was not cleaned after {mode}");
        if mode == "panic" {
            assert!(String::from_utf8_lossy(&output.stderr)
                .contains("intentional fixture artifact regression panic"));
            assert_eq!(
                fs::read_to_string(artifacts.join(home.file_name().unwrap()).join("serve.log"))
                    .expect("failed fixture log was not preserved"),
                LOG
            );
        } else {
            assert!(
                !artifacts.exists(),
                "successful fixture created failure artifacts"
            );
        }
    }
}

#[test]
fn fixture_startup_requires_a_nonregistering_bridge_roundtrip() {
    let mut fixture = Fixture::new();
    let listener = common::bind_private_unix(&fixture.sock);
    fs::write(
        fixture.root.join("serve.log"),
        "pi-famulus serve: supervising\n",
    )
    .unwrap();
    let (ready, readiness) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            fixture.wait_supervised();
            ready.send(()).unwrap();
        });
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        assert!(
            reader.read_line(&mut line).unwrap() > 0,
            "startup returned after a bare connect without a bridge RPC"
        );
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            request["op"], "list",
            "readiness must not register a session"
        );
        assert!(request["id"].is_string());
        assert!(matches!(
            readiness.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        writeln!(
            reader.get_mut(),
            "{}",
            json!({"id":request["id"],"ok":true,"sessions":[]})
        )
        .unwrap();
        readiness.recv_timeout(TIMEOUT).unwrap();
        waiter.join().unwrap();
    });
}

#[test]
fn peer_reads_a_reply_the_bridge_wrote_before_closing() {
    let (client, server) = UnixStream::pair().unwrap();
    let mut peer = Peer::new(client);
    let mut server = BufReader::new(server);
    let reply = thread::spawn(move || {
        let mut line = String::new();
        server.read_line(&mut line).unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        writeln!(server.get_mut(), "{}", json!({"id":request["id"],"ok":true})).unwrap();
    });
    let deadline = Instant::now() + TIMEOUT;
    peer.try_write(&json!({"id":"r1","op":"list"}), deadline).unwrap();
    reply.join().unwrap();
    // The bridge has closed; on macOS its reply is still buffered here.
    thread::sleep(Duration::from_millis(50));
    assert_eq!(peer.try_read(deadline).unwrap()["id"], "r1");
}

#[test]
fn fixture_startup_retries_a_bridge_closed_during_upgrade() {
    let mut fixture = Fixture::new();
    let listener = common::bind_private_unix(&fixture.sock);
    listener.set_nonblocking(true).unwrap();
    fs::write(
        fixture.root.join("serve.log"),
        "pi-famulus serve: supervising\n",
    )
    .unwrap();
    fixture.child = Some(
        common::command("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    thread::scope(|scope| {
        let waiter = scope.spawn(|| fixture.wait_supervised());
        let deadline = Instant::now() + TIMEOUT;
        for attempt in 0..2 {
            let stream = loop {
                match listener.accept() {
                    // BSD-derived systems inherit O_NONBLOCK from the listener;
                    // the probe may not have written its request yet.
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        break stream;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            !waiter.is_finished(),
                            "readiness did not retry a closed bridge"
                        );
                        assert!(
                            Instant::now() < deadline,
                            "readiness never retried bridge RPC"
                        );
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("accept readiness probe: {error}"),
                }
            };
            stream.set_read_timeout(Some(TIMEOUT)).unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(
                request["op"], "list",
                "readiness must not register a session"
            );
            if attempt == 1 {
                writeln!(
                    reader.get_mut(),
                    "{}",
                    json!({"id":request["id"],"ok":true,"sessions":[]})
                )
                .unwrap();
            }
        }
        waiter.join().unwrap();
    });
}

#[test]
fn existing_state_directory_and_symlink_target_permissions_are_preserved() {
    for symlink in [false, true] {
        let mut fixture = Fixture::new();
        let target = if symlink {
            fixture.root.join("existing-state-target")
        } else {
            fixture.root.join("state")
        };
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o750)).unwrap();
        if symlink {
            std::os::unix::fs::symlink(&target, fixture.root.join("state")).unwrap();
        }
        // With an MCP listener and no configured token the bridge writes a
        // generated one into the state directory.
        fixture.start_with(&["--mcp-listen", "127.0.0.1:0"], &[]);
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o750,
            "serve chmodded existing state directory (symlink={symlink})"
        );
        assert_eq!(
            fs::metadata(target.join("mcp-token"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        if symlink {
            assert!(fs::symlink_metadata(fixture.root.join("state"))
                .unwrap()
                .file_type()
                .is_symlink());
        }
    }
}

#[test]
fn local_only_toml_starts_without_token_and_leaves_an_old_device_file_alone() {
    let mut fixture = Fixture::new();
    fixture.start();
    assert!(fixture.sessions().is_empty());
    let path = fixture.root.join("state/device.json");
    assert!(!path.exists(), "the bridge wrote a device.json");
    assert_eq!(
        fs::metadata(&fixture.sock).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(fixture.root.join("state"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    // Earlier versions kept a device id in this file and refused to start on
    // one they could not parse. It is the user's file now: whatever it holds,
    // the bridge starts and leaves it as it is.
    fixture.stop();
    for left in [&br#"{"device_id":"0d0f4c1e-6a55-4d0a-9d0e-0f2f3a4b5c6d"}"#[..], b"not json"] {
        fs::write(&path, left).unwrap();
        fixture.start();
        assert!(fixture.sessions().is_empty());
        assert_eq!(fs::read(&path).unwrap(), left);
        fixture.stop();
    }
}

#[test]
fn socket_cli_flag_overrides_shared_config() {
    let mut fixture = Fixture::new();
    let configured = fixture.sock.clone();
    fixture.sock = fixture.root.join("flag.sock");
    let flag = fixture.sock.to_str().unwrap().to_string();
    fixture.start_with(&["--sock", &flag], &[]);
    assert!(
        !configured.exists(),
        "configured socket unexpectedly bound despite CLI override"
    );
    let output = fixture.run(&["--sock", &flag, "agents", "--json"]);
    assert!(
        output.status.success(),
        "--sock did not select the running bridge: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn malformed_config_fails_cli_commands_and_leaves_serve_without_a_bridge() {
    let mut fixture = Fixture::new();
    fs::write(fixture.root.join("client.toml"), "local_only = [broken\n").unwrap();
    let output = fixture.run(&["agents"]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr).to_lowercase();
    assert!(
        error.contains("toml") || error.contains("config") || error.contains("parse"),
        "wrong config error: {error}"
    );
    fixture.spawn_serve(&[], &[]);
    let deadline = Instant::now() + TIMEOUT;
    while !fixture.log().contains("intercom unavailable") {
        assert!(
            Instant::now() < deadline,
            "serve did not report the unusable configuration: {}",
            fixture.log()
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(fixture.log().contains("parse"), "{}", fixture.log());
    assert!(!fixture.sock.exists());
}

#[test]
fn registration_refresh_and_disconnect_keep_directory_live() {
    let mut fixture = Fixture::new();
    fixture.start();
    let mut plugin = fixture.plugin("one", "busy");
    let rows = fixture.sessions();
    let row = rows
        .iter()
        .find(|row| row["id"] == "pi/one")
        .expect("registered Pi visible");
    assert_eq!(row["name"], "name-one");
    assert_eq!(row["harness"], "pi");
    assert_eq!(row["cwd"], "/fixture/project");
    assert_eq!(row["status"], "busy");
    assert_eq!(row["updated_at"], 123456789);
    assert_eq!(row["notify_idle"], true);
    plugin.register("pi/one", "waiting", &["read_receipts", "idle_state_v1"]);
    assert_eq!(
        fixture
            .sessions()
            .iter()
            .filter(|s| s["id"] == "pi/one")
            .count(),
        1
    );
    assert_eq!(
        fixture.sessions().iter().find(|s| s["id"] == "pi/one").unwrap()["status"],
        "waiting"
    );
    // The connection speaks for this one session and no other.
    plugin.reject(
        json!({"op":"register","session":{"id":"two","status":"idle"}}),
        "session id mismatch",
    );
    assert!(!fixture.sessions().iter().any(|s| s["id"] == "pi/two"));
    drop(plugin);
    fixture.wait_absent("pi/one");
}

#[test]
fn replacement_owner_survives_the_old_connection_and_rejects_old_send() {
    let mut fixture = Fixture::new();
    fixture.start();
    let mut old = fixture.plugin("owner", "busy");
    let mut replacement = fixture.plugin("owner", "idle");
    let mut target = fixture.plugin("target", "busy");
    // The manager closes the connection a session was rebound from. A send
    // already on its way is refused or never answered.
    let stale = old.try_call(
        json!({"op":"send","to":"pi/target","body":"must not arrive"}),
        Instant::now() + TIMEOUT,
    );
    assert!(
        !matches!(&stale, Ok(reply) if reply["ok"] == true),
        "the old connection still sent: {stale:?}"
    );
    target.no_event();
    drop(old);
    assert!(fixture.sessions().iter().any(|s| s["id"] == "pi/owner"));
    let sent = replacement.ok(json!({"op":"send","to":"pi/target","body":"current owner"}));
    assert_eq!(target.event("deliver")["message_id"], sent["message_id"]);
}

#[test]
fn local_send_and_read_receipt_preserve_identity_and_body() {
    let mut fixture = Fixture::new();
    fixture.start();
    let mut sender = fixture.plugin("sender", "busy");
    let mut target = fixture.plugin("target", "busy");
    let sent = sender
        .ok(json!({"op":"send","to":"pi/target","body":"hello\n世界","reply_to":"pi/sender"}));
    assert_eq!(sent["status"], "delivered");
    let mid = sent["message_id"].as_str().expect("message id");
    assert!(!mid.is_empty());
    let delivered = target.event("deliver");
    assert_eq!(delivered["message_id"], mid);
    assert_eq!(delivered["session_id"], "pi/target");
    assert_eq!(delivered["from"], "pi/sender");
    assert_eq!(delivered["body"], "hello\n世界");
    assert_eq!(delivered["reply_to"], "pi/sender");
    target.ok(json!({"op":"receipt","message_id":mid,"status":"read"}));
    let receipt = sender.event("receipt");
    assert_eq!(receipt["message_id"], mid);
    assert_eq!(receipt["from"], "pi/target");
    assert_eq!(receipt["status"], "read");
    target.ok(json!({"op":"receipt","message_id":mid,"status":"read"}));
    sender.no_event();
}

#[test]
fn forged_cross_session_receipt_does_not_consume_the_real_target_route() {
    let mut fixture = Fixture::new();
    fixture.start();
    let mut sender = fixture.plugin("sender", "busy");
    let mut target = fixture.plugin("target", "busy");
    let mut stranger = fixture.plugin("stranger", "busy");
    let sent = sender.ok(json!({"op":"send","to":"pi/target","body":"private"}));
    let mid = sent["message_id"].clone();
    target.event("deliver");
    stranger.ok(json!({"op":"receipt","message_id":mid,"status":"read"}));
    sender.no_event();
    target.ok(json!({"op":"receipt","message_id":mid,"status":"read"}));
    assert_eq!(sender.event("receipt")["message_id"], mid);
}

#[test]
fn receipt_validation_and_unknown_operations_leave_connection_usable() {
    let mut fixture = Fixture::new();
    fixture.start();
    let mut unbound = fixture.session("target");
    unbound.reject(
        json!({"op":"receipt","message_id":"missing","status":"read"}),
        "registered",
    );
    unbound.reject(json!({"op":"register"}), "session.id");
    unbound.reject(json!({"op":"not-an-operation"}), "not registered");
    unbound.ok(json!({"op":"list"}));
    unbound.register("target", "busy", &["read_receipts"]);
    unbound.reject(
        json!({"op":"receipt","message_id":"missing","status":"delivered"}),
        "read or dropped",
    );
    unbound.reject(json!({"op":"receipt","status":"read"}), "message_id");
    unbound.reject(json!({"op":"not-an-operation"}), "not available");
    unbound.ok(json!({"op":"list"}));
    // The bridge's own socket names an operation it does not know.
    let mut cli = fixture.connect();
    cli.reject(json!({"op":"not-an-operation"}), "unknown");
    cli.ok(json!({"op":"list"}));
}

#[test]
fn local_unknown_and_ambiguous_cli_targets_never_deliver() {
    let mut fixture = Fixture::new();
    fixture.start();
    let mut a = fixture.plugin("same-a", "busy");
    let mut b = fixture.plugin("same-b", "busy");
    let unknown = fixture.run(&["send", "pi/missing", "must not deliver"]);
    assert!(!unknown.status.success());
    let ambiguous = fixture.run(&["send", "same", "must not deliver"]);
    assert!(!ambiguous.status.success());
    assert!(String::from_utf8_lossy(&ambiguous.stderr).contains("ambiguous"));
    a.no_event();
    b.no_event();
}

#[test]
fn cli_exact_send_and_agents_use_the_same_local_directory() {
    let mut fixture = Fixture::new();
    fixture.start();
    let mut target = fixture.plugin("cli-target", "busy");
    let agents = fixture.run(&["agents", "--json"]);
    assert_cli_ok(&agents);
    let rows: Value = serde_json::from_slice(&agents.stdout).expect("agents --json");
    assert!(rows
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["id"] == "pi/cli-target"));
    let sent = fixture.run(&["send", "pi/cli-target", "from CLI"]);
    assert_cli_ok(&sent);
    assert_eq!(target.event("deliver")["body"], "from CLI");
}

#[test]
fn idle_is_one_shot_bound_to_watcher_and_not_a_message_receipt() {
    let mut fixture = Fixture::new();
    fixture.start_clocked();
    let mut watcher = fixture.plugin("watcher", "busy");
    let mut target = fixture.plugin("target", "busy");
    let mut stranger = fixture.plugin("stranger", "busy");
    // A session watches as itself and as nobody else.
    watcher.reject(
        json!({"op":"subscribe_idle","to":"pi/target","as":"pi/stranger"}),
        "as= is not available",
    );
    let subscribed = watcher.ok(json!({"op":"subscribe_idle","to":"pi/target"}));
    assert_eq!(subscribed["status"], "subscribed");
    assert!(!subscribed["delivery_mode"]
        .as_str()
        .unwrap_or_default()
        .is_empty());
    let id = subscribed["subscription_id"].clone();
    assert!(id.as_str().is_some_and(|s| !s.is_empty()));
    target.register("target", "waiting", &["read_receipts", "idle_state_v1"]);
    watcher.quiet_for(&fixture, IDLE_QUIET_MS);
    target.register("target", "idle", &["read_receipts", "idle_state_v1"]);
    fixture.let_pass(IDLE_SETTLED_MS);
    let notice = watcher.event("idle_notice");
    assert_eq!(notice["subscription_id"], id);
    assert_eq!(notice["status"], "idle");
    assert_eq!(notice["session_id"], "pi/watcher");
    assert_eq!(notice["from"], "pi/target");
    assert!(notice.get("body").is_none_or(|v| v == ""));
    let status = fixture.connect().ok(json!({"op":"idle_status","subscription_id":id}));
    assert_eq!(status["status"], "idle");
    stranger.reject(
        json!({"op":"idle_status","subscription_id":id}),
        "not available to a pi session",
    );
    stranger.no_event();
    target.register("target", "busy", &["read_receipts", "idle_state_v1"]);
    target.register("target", "idle", &["read_receipts", "idle_state_v1"]);
    watcher.quiet_for(&fixture, IDLE_QUIET_MS);
}

#[test]
fn idle_requires_capability_and_explicit_local_watcher() {
    let mut fixture = Fixture::new();
    fixture.start();
    let mut watcher = fixture.plugin("watcher", "busy");
    let mut old = fixture.session("legacy");
    old.register("legacy", "idle", &["read_receipts"]);
    watcher.reject(json!({"op":"subscribe_idle","to":"pi/legacy"}), "upgrade");
    fixture
        .connect()
        .reject(json!({"op":"subscribe_idle","to":"pi/watcher"}), "watcher");
    fixture.connect().reject(
        json!({"op":"idle_status","subscription_id":"missing"}),
        "unknown",
    );
}

#[test]
fn idle_explicit_unregister_is_exit_but_transport_loss_is_not() {
    let mut fixture = Fixture::new();
    fixture.start_clocked();
    let mut watcher = fixture.plugin("watcher", "busy");
    let mut target = fixture.plugin("target", "busy");
    let subscription = watcher.ok(json!({"op":"subscribe_idle","to":"pi/target"}));
    drop(target);
    fixture.wait_absent("pi/target");
    watcher.quiet_for(&fixture, IDLE_QUIET_MS);
    let status = fixture
        .connect()
        .ok(json!({"op":"idle_status","subscription_id":subscription["subscription_id"]}));
    assert_eq!(status["status"], "subscribed");
    target = fixture.plugin("target", "busy");
    target.ok(json!({"op":"unregister"}));
    // The exit notice goes out on the next maintenance tick.
    fixture.let_pass(IDLE_SETTLED_MS);
    assert_eq!(watcher.event("idle_notice")["status"], "exited");
}

#[test]
fn watcher_replacement_cancels_old_subscription_without_notifying_new_owner() {
    let mut fixture = Fixture::new();
    fixture.start_clocked();
    let mut watcher = fixture.plugin("watcher", "busy");
    let mut target = fixture.plugin("target", "busy");
    let subscription = watcher.ok(json!({"op":"subscribe_idle","to":"pi/target"}));
    let mut replacement = fixture.plugin("watcher", "busy");
    target.register("target", "idle", &["read_receipts", "idle_state_v1"]);
    let status = fixture
        .connect()
        .ok(json!({"op":"idle_status","subscription_id":subscription["subscription_id"]}));
    assert_ne!(status["status"], "subscribed");
    replacement.quiet_for(&fixture, IDLE_QUIET_MS);
}

#[test]
fn idle_per_watcher_capacity_rejects_fifth_without_evicting_first() {
    let mut fixture = Fixture::new();
    fixture.start();
    let mut watcher = fixture.plugin("watcher", "busy");
    let _target = fixture.plugin("target", "busy");
    let mut ids = Vec::new();
    for _ in 0..4 {
        ids.push(
            watcher.ok(json!({"op":"subscribe_idle","to":"pi/target"}))["subscription_id"].clone(),
        );
    }
    watcher.reject(json!({"op":"subscribe_idle","to":"pi/target"}), "capacity");
    for id in ids {
        assert_eq!(
            fixture.connect().ok(json!({"op":"idle_status","subscription_id":id}))["status"],
            "subscribed"
        );
    }
}

#[test]
fn publication_unpublish_restore_requires_fresh_registration() {
    let mut fixture = Fixture::new();
    fixture.start();
    let mut target = fixture.plugin("target", "busy");
    let mut admin = fixture.connect();
    admin.ok(json!({"op":"session_unpublish","args":["pi/target"]}));
    fixture.wait_absent("pi/target");
    // The owner's port is closed under it, which its extension is told.
    target.event("intercom_reset");
    let rows = admin.ok(json!({"op":"session_registrations","all":true}));
    assert!(rows["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["id"] == "pi/target" && s["status"] == "unpublished"));
    target.reject(
        json!({"op":"register","session":{"id":"target"}}),
        "unpublished",
    );
    admin.ok(json!({"op":"session_restore","args":["pi/target"]}));
    assert!(!fixture.sessions().iter().any(|s| s["id"] == "pi/target"));
    let rows = admin.ok(json!({"op":"session_registrations","all":true}));
    assert!(rows["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["id"] == "pi/target" && s["status"] == "restoring"));
    target.register("target", "idle", &["read_receipts", "idle_state_v1"]);
    assert!(fixture.sessions().iter().any(|s| s["id"] == "pi/target"));
    target.ok(json!({"op":"unregister"}));
}

#[test]
fn publication_batch_validation_is_atomic_local_and_unbound_only() {
    let mut fixture = Fixture::new();
    fixture.start();
    let mut plugin = fixture.plugin("keep", "busy");
    plugin.reject(
        json!({"op":"session_unpublish","args":["pi/keep"]}),
        "not available to a pi session",
    );
    let mut admin = fixture.connect();
    admin.reject(
        json!({"op":"session_unpublish","machine":"remote","args":["pi/keep"]}),
        "local-only",
    );
    admin.reject(
        json!({"op":"session_unpublish","args":["pi/keep","pi/missing"]}),
        "unknown",
    );
    assert!(fixture.sessions().iter().any(|s| s["id"] == "pi/keep"));
    admin.reject(json!({"op":"session_unpublish","args":["keep"]}), "exact");
    admin.reject(json!({"op":"session_unpublish","args":[]}), "1..");
    assert!(fixture.sessions().iter().any(|s| s["id"] == "pi/keep"));
}

#[test]
fn jsonl_fragmentation_pipelining_and_oversize_do_not_break_other_clients() {
    let mut fixture = Fixture::new();
    fixture.start();
    let mut peer = fixture.connect();
    let stream = peer.reader.get_mut();
    stream.write_all(b"{\"id\":\"split\",\"op\":").unwrap();
    stream
        .write_all(b"\"list\"}\n{\"id\":\"second\",\"op\":\"list\"}\n")
        .unwrap();
    assert_eq!(peer.read()["id"], "split");
    assert_eq!(peer.read()["id"], "second");
    // A line that is not a request is answered, then the connection ends.
    let mut garbled = fixture.connect();
    garbled.reader.get_mut().write_all(b"not a request\n").unwrap();
    assert_eq!(garbled.read(), json!({"error":"invalid JSON request"}));
    let closed = garbled.try_read(Instant::now() + TIMEOUT);
    assert!(
        matches!(&closed, Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof),
        "the connection stayed open after an invalid line: {closed:?}"
    );
    let mut oversized = fixture.connect();
    let bytes = vec![b'x'; (1 << 20) + 1];
    let _ = oversized.reader.get_mut().write_all(&bytes);
    let _ = oversized.reader.get_mut().write_all(b"\n");
    assert!(fixture.connect().ok(json!({"op":"list"}))["sessions"].is_array());
}

#[test]
fn live_socket_is_never_stolen_by_a_second_manager_home() {
    let mut fixture = Fixture::new();
    fixture.start();
    let _plugin = fixture.plugin("first-home", "busy");
    let mut other = Fixture::new();
    other.spawn_serve(&["--sock", fixture.sock.to_str().unwrap()], &[]);
    let deadline = Instant::now() + TIMEOUT;
    while !other.log().contains("intercom unavailable") {
        assert!(
            Instant::now() < deadline,
            "second manager did not refuse the live socket: {}",
            other.log()
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(other.log().contains("in use"), "{}", other.log());
    assert!(fixture
        .sessions()
        .iter()
        .any(|row| row["id"] == "pi/first-home"));
}

/// A pi session's extension, as a process the manager hosts: it registers
/// the session on the manager socket, watches `pi/target`, and appends every
/// frame it is sent to a file.
const TASK_WATCHER: &str = r#"
import json, os, signal, socket, struct, sys
signal.signal(signal.SIGTERM, signal.SIG_IGN)
stream = socket.socket(socket.AF_UNIX)
stream.connect(sys.argv[1])
out = open(sys.argv[2], 'a')
for request in [
    {'id': 'hello', 'type': 'hello', 'client_kind': 'extension', 'session_id': 'task-watcher', 'pi_pid': os.getpid()},
    {'id': 'register', 'type': 'intercom', 'op': {'op': 'register', 'session': {'id': 'task-watcher', 'name': 'task watcher', 'cwd': '/fixture/project', 'status': 'busy', 'caps': ['read_receipts', 'idle_state_v1'], 'updated_at': 1}}},
    {'id': 'subscribe', 'type': 'intercom', 'op': {'op': 'subscribe_idle', 'to': 'pi/target'}},
]:
    body = json.dumps(dict(request, v=1)).encode()
    stream.sendall(struct.pack('>I', len(body)) + body)
received = b''
while True:
    while len(received) >= 4 and len(received) - 4 >= struct.unpack('>I', received[:4])[0]:
        size = struct.unpack('>I', received[:4])[0]
        out.write(received[4:4 + size].decode() + '\n')
        out.flush()
        received = received[4 + size:]
    chunk = stream.recv(65536)
    if not chunk:
        break
    received += chunk
"#;


#[test]
fn shutdown_notifies_a_task_hosted_idle_watcher_before_terminating_it() {
    let mut fixture = Fixture::new();
    fixture.start();
    let target = fixture.plugin("target", "busy");
    let script = fixture.root.join("watcher.py");
    fs::write(&script, TASK_WATCHER).unwrap();
    let frames = fixture.root.join("watcher.jsonl");
    let mut manager = common::Conn::new(
        UnixStream::connect(fixture.root.join("manager/manager.sock")).unwrap(),
    );
    manager.hello_ext("watcher-host");
    manager.request_ok(json!({"type":"start","kind":"shell","command":format!("exec python3 {} {} {}", script.display(), fixture.root.join("manager/manager.sock").display(), frames.display()),"cwd":fixture.root,"env":{},"run_in_background":true}));
    let deadline = Instant::now() + TIMEOUT;
    let subscription = loop {
        let subscribed = fs::read_to_string(&frames)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|frame| frame["id"] == "subscribe");
        if let Some(frame) = subscribed {
            assert_eq!(frame["status"], "subscribed", "{frame}");
            break frame["subscription_id"].clone();
        }
        assert!(
            Instant::now() < deadline,
            "task watcher never subscribed: {}",
            fixture.log()
        );
        thread::sleep(Duration::from_millis(20));
    };
    let pid = fixture.daemon_pid();
    fixture.release_lease();
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGTERM) }, 0);
    fixture.wait_exit(pid, TIMEOUT, "manager did not shut down");
    let notices: Vec<Value> = fs::read_to_string(&frames)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|frame| frame["event"] == "intercom" && frame["frame"]["type"] == "idle_notice")
        .map(|mut frame| frame["frame"].take())
        .collect();
    assert!(
        notices
            .iter()
            .any(|n| n["subscription_id"] == subscription && n["status"] == "unavailable"),
        "task-hosted watcher was terminated before its watch settled: {notices:?}"
    );
    drop(target);
}

fn manager_status_connection(fixture: &Fixture) -> common::Conn {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Ok(stream) = UnixStream::connect(fixture.root.join("manager/manager.sock")) {
            let mut manager = common::Conn::new(stream);
            manager.hello_ext("status-session");
            manager.request_ok(json!({"type":"status"}));
            return manager;
        }
        assert!(Instant::now() < deadline, "{}", fixture.log());
        thread::sleep(Duration::from_millis(10));
    }
}

/// The harness switch is the only way to run a manager without its bridge:
/// whatever the config says, nothing is bound, written or dialed under it.
#[test]
fn hosted_manager_messaging_is_off_only_under_the_environment_switch() {
    for mut settings in [
        json!({}),
        json!({"server":"http://127.0.0.1:1","token":"bootstrap"}),
        json!({"localOnly":true}),
        json!({"enabled":true,"localOnly":true}),
    ] {
        let mut fixture = Fixture::with_private_binary();
        let relay = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        relay.set_nonblocking(true).unwrap();
        if settings.get("server").is_some() {
            settings["server"] = json!(format!("http://{}", relay.local_addr().unwrap()));
        }
        let mut command = fixture.base_command();
        settings["sock"] = json!(fixture.sock);
        settings["stateDir"] = json!(fixture.root.join("state"));
        fs::write(
            fixture.root.join("manager/config.json"),
            serde_json::to_vec(&json!({"messaging":settings})).unwrap(),
        )
        .unwrap();
        command.env("PI_FAMULUS_NO_INTERCOM", "1");
        let log = fs::File::create(fixture.root.join("serve.log")).unwrap();
        fixture.child = Some(
            command
                .arg("serve")
                .stdout(Stdio::from(log.try_clone().unwrap()))
                .stderr(Stdio::from(log))
                .spawn()
                .unwrap(),
        );
        let mut manager = manager_status_connection(&fixture);
        let status = manager.request_ok(json!({"type":"status"}));
        assert_eq!(status["messaging"]["state"], "inactive", "{status}");
        assert_eq!(status["messaging"]["connected_peers"], 0, "{status}");
        assert!(
            status["messaging"]["error"]
                .as_str()
                .unwrap_or("")
                .is_empty(),
            "{status}"
        );
        let response = manager.request(json!({"type":"intercom","op":{"op":"list"}}));
        assert_eq!(
            response["error"]["code"], "E_INTERCOM_DISABLED",
            "{response}"
        );
        assert!(!fixture.sock.exists());
        assert!(!fixture.root.join("state").exists());
        assert!(!fixture.root.join("manager/messaging").exists());
        assert!(
            relay.accept().is_err(),
            "disabled messaging connected to the relay"
        );
    }
}

#[test]
fn manager_status_reports_local_only_mesh_and_device_name() {
    let mut fixture = Fixture::new();
    fixture.start();
    let mut manager = common::Conn::new(
        UnixStream::connect(fixture.root.join("manager/manager.sock")).unwrap(),
    );
    manager.hello_ext("status-session");
    let status = manager.request_ok(json!({"type":"status"}));
    assert_eq!(status["messaging"]["state"], "localOnly", "{status}");
    assert_eq!(status["messaging"]["name"], "fixture-host", "{status}");
    assert_eq!(status["messaging"]["connected_peers"], 0, "{status}");
}

#[test]
fn manager_status_reports_a_bridge_that_did_not_start() {
    let mut fixture = Fixture::new();
    fs::write(fixture.root.join("client.toml"), "local_only = [broken\n").unwrap();
    fixture.spawn_serve(&[], &[]);
    let deadline = Instant::now() + TIMEOUT;
    while !fixture.log().contains("intercom unavailable") {
        assert!(Instant::now() < deadline, "{}", fixture.log());
        thread::sleep(Duration::from_millis(10));
    }
    let mut manager = common::Conn::new(
        UnixStream::connect(fixture.root.join("manager/manager.sock")).unwrap(),
    );
    manager.hello_ext("status-session");
    let messaging = manager.request_ok(json!({"type":"status"}))["messaging"].clone();
    assert_eq!(messaging["state"], "unavailable", "{messaging}");
    assert!(
        messaging["error"].as_str().is_some_and(|e| !e.is_empty()),
        "{messaging}"
    );
}

#[test]
fn intercom_and_famulus_tasks_share_foreground_manager_pid_and_shutdown() {
    let mut fixture = Fixture::new();
    fixture.start();
    let serve_pid = fixture.daemon_pid();
    let mut manager = common::Conn::new(
        UnixStream::connect(fixture.root.join("manager/manager.sock"))
            .expect("existing manager framed socket"),
    );
    let hello = manager.hello_ext("coexist-session");
    assert_eq!(
        hello["ok"], true,
        "existing manager protocol failed: {hello}"
    );
    assert_eq!(
        hello["pid"], serve_pid,
        "the bridge must run inside the manager, not a separate process"
    );
    let status = fixture.run(&["status", "--tools", "--json"]);
    assert_cli_ok(&status);
    let report: Value = serde_json::from_slice(&status.stdout).expect("intercom status JSON");
    assert_eq!(
        report["pid"], serve_pid,
        "intercom and framed manager must report one PID"
    );
    let task = manager.request_ok(json!({"type":"start","kind":"shell","command":"printf coexist-ok; sleep 30","cwd":fixture.root,"env":{},"run_in_background":true}));
    let task_id = task["task_id"].as_str().unwrap();
    let mut sender = fixture.plugin("coexist-sender", "busy");
    let mut target = fixture.plugin("coexist-target", "busy");
    let sent = sender.ok(json!({"op":"send","to":"pi/coexist-target","body":"task still running"}));
    assert_eq!(target.event("deliver")["message_id"], sent["message_id"]);
    let listed = manager.request_ok(json!({"type":"list"}));
    assert!(
        listed["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["task_id"] == task_id && row["status"] == "running"),
        "intercom disrupted existing task: {listed}"
    );
    manager.request_ok(json!({"type":"stop","task_id":task_id}));
    let mut control =
        common::Conn::new(UnixStream::connect(fixture.root.join("manager/manager.sock")).unwrap());
    control.hello_cli();
    fixture.release_lease();
    control.request_ok(json!({"type":"shutdown"}));
    fixture.wait_exit(serve_pid, TIMEOUT, "shared manager failed to shut down");
    assert!(
        UnixStream::connect(&fixture.sock).is_err(),
        "Pi listener survived manager shutdown"
    );
}

#[test]
fn shutdown_with_live_task_and_idle_watch_reports_unavailable_and_exits() {
    let mut fixture = Fixture::new();
    fixture.start();
    let mut manager =
        common::Conn::new(UnixStream::connect(fixture.root.join("manager/manager.sock")).unwrap());
    manager.hello_ext("shutdown-live-session");
    let task = manager.request_ok(json!({"type":"start","kind":"shell","command":"sleep 30","cwd":fixture.root,"env":{},"run_in_background":true}));
    let task_id = task["task_id"].as_str().unwrap().to_string();
    let mut watcher = fixture.plugin("shutdown-watcher", "busy");
    let _target = fixture.plugin("shutdown-target", "busy");
    let subscription = watcher.ok(json!({"op":"subscribe_idle","to":"pi/shutdown-target"}));
    assert_eq!(subscription["delivery_mode"], "pi_push");
    let listed = manager.request_ok(json!({"type":"list"}));
    let pid = listed["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["task_id"] == task_id && row["status"] == "running")
        .and_then(|row| row["pid"].as_u64())
        .unwrap_or_else(|| panic!("live task missing before shutdown: {listed}"))
        as u32;
    assert!(common::pid_alive(pid));
    let mut control =
        common::Conn::new(UnixStream::connect(fixture.root.join("manager/manager.sock")).unwrap());
    control.hello_cli();
    let daemon = fixture.daemon_pid();
    fixture.release_lease();
    control.request_ok(json!({"type":"shutdown"}));
    let notice = watcher.event("idle_notice");
    assert_eq!(notice["subscription_id"], subscription["subscription_id"]);
    assert_eq!(notice["status"], "unavailable");
    fixture.wait_exit(
        daemon,
        TIMEOUT,
        "manager hung shutting down live task with an active idle watch",
    );
    assert!(
        common::poll_true(TIMEOUT, || !common::pid_alive(pid)),
        "live task survived manager shutdown"
    );
    assert!(UnixStream::connect(&fixture.sock).is_err());
}

#[test]
fn mixed_version_watchers_share_one_target_without_pushing_to_legacy_plugin() {
    let mut fixture = Fixture::new();
    fixture.start_clocked();
    let mut modern = fixture.plugin("modern-watcher", "busy");
    let mut legacy = fixture.session("legacy-watcher");
    legacy.register("legacy-watcher", "busy", &["read_receipts"]);
    let mut target = fixture.plugin("mixed-target", "busy");
    let pushed = modern.ok(json!({"op":"subscribe_idle","to":"pi/mixed-target"}));
    let polled = legacy.ok(json!({"op":"subscribe_idle","to":"pi/mixed-target"}));
    assert_eq!(pushed["delivery_mode"], "pi_push");
    assert_eq!(polled["delivery_mode"], "query_only");
    target.register("mixed-target", "idle", &["read_receipts", "idle_state_v1"]);
    fixture.let_pass(IDLE_SETTLED_MS);
    let notice = modern.event("idle_notice");
    assert_eq!(notice["subscription_id"], pushed["subscription_id"]);
    assert_eq!(notice["status"], "idle");
    assert_eq!(
        fixture.connect().ok(json!({"op":"idle_status","subscription_id":polled["subscription_id"]}))
            ["status"],
        "idle"
    );
    legacy.quiet_for(&fixture, IDLE_QUIET_MS);
    let sent = legacy.ok(json!({"op":"send","to":"pi/modern-watcher","body":"from legacy"}));
    assert_eq!(modern.event("deliver")["message_id"], sent["message_id"]);
    let reply = modern.ok(json!({"op":"send","to":"pi/legacy-watcher","body":"to legacy"}));
    assert_eq!(legacy.event("deliver")["message_id"], reply["message_id"]);
}
