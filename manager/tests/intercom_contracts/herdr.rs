use super::*;

use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};

/// The pane herdr answers `pane.process_info` for when no `pane_id` is given.
const FOCUSED_PANE: &str = "w0:p0";
/// The pid of every stub pane's shell.
const SHELL_PID: u32 = 4000;
/// herdr 0.9.5 kept listing an exited pi (agent and agent_session) for
/// 0.06-0.35s after its pid died; the stub uses the worst case seen.
const AGENT_REPORT_LAG: Duration = Duration::from_millis(350);

pub(super) struct Herdr {
    pub(super) path: PathBuf,
    pub(super) requests: mpsc::Receiver<Value>,
    panes: Arc<std::sync::Mutex<Vec<Value>>>,
    foreground: Arc<std::sync::Mutex<Vec<Value>>>,
    failing: Arc<std::sync::Mutex<Vec<String>>>,
    hold_pane_list: Arc<std::sync::Mutex<Option<mpsc::Receiver<()>>>>,
    /// How long herdr keeps listing an agent after it exits.
    lag: std::sync::Mutex<Duration>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Herdr {
    pub(super) fn new(fixture: &Fixture) -> Self {
        let path = fixture.root.join("herdr.sock");
        let listener = common::bind_private_unix(&path);
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let (tx, requests) = mpsc::channel();
        let panes = Arc::new(std::sync::Mutex::new(vec![
            json!({"pane_id":"pane-one","workspace_id":"ws-one","cwd":"/fixture/project","label":"Live Pi","agent":"pi","agent_status":"busy","agent_session":{"source":"native","agent":"pi","kind":"session_id","value":"pi-pane"}}),
            json!({"pane_id":"pane-new","workspace_id":"ws-one","cwd":"/fixture/new","label":"Created Pi","agent":"pi","agent_status":"idle","agent_session":{"source":"native","agent":"pi","kind":"session_id","value":"pi-created"}}),
        ]));
        let listed_panes = panes.clone();
        let foreground = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let running = foreground.clone();
        let failing = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let refused = failing.clone();
        let hold_pane_list = Arc::new(std::sync::Mutex::new(None::<mpsc::Receiver<()>>));
        let held = hold_pane_list.clone();
        let worker = thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let mut stream = match listener.accept() {
                    // BSD-derived systems inherit O_NONBLOCK from the listener.
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut line = String::new();
                if BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap_or(0)
                    == 0
                {
                    continue;
                }
                let Ok(request) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let _ = tx.send(request.clone());
                let method = request["method"].as_str().unwrap_or_default().to_string();
                if refused.lock().unwrap().contains(&method) {
                    let response = json!({"id":request["id"],"error":{"code":"failed","message":format!("fixture refuses {method}")}});
                    let _ = stream.write_all(format!("{response}\n").as_bytes());
                    continue;
                }
                let result = match request["method"].as_str().unwrap_or_default() {
                    "ping" => json!({"type":"pong","version":"fixture","protocol":5}),
                    "workspace.list" => {
                        json!({"type":"workspace_list","workspaces":[{"workspace_id":"ws-one","label":"Project"}]})
                    }
                    "pane.list" => {
                        let release = held.lock().unwrap().take();
                        if let Some(release) = release {
                            let _ = release.recv_timeout(Duration::from_secs(3));
                        }
                        json!({"type":"pane_list","panes":*listed_panes.lock().unwrap()})
                    }
                    "workspace.create" => {
                        json!({"type":"workspace_created","workspace":{"workspace_id":"ws-new","label":"New workspace"},"root_pane":{"pane_id":"pane-new","workspace_id":"ws-new","cwd":"/fixture/new"}})
                    }
                    "tab.create" => {
                        json!({"type":"tab_created","root_pane":{"pane_id":"pane-new","workspace_id":"ws-one","cwd":"/fixture/new"}})
                    }
                    "agent.read" => json!({"type":"pane_read","read":{"text":"pane output\n世界"}}),
                    // As herdr 0.9.5 does: only `pane_id` selects the pane;
                    // without it the answer is for the focused pane. An idle
                    // shell lists itself, and the terminal's foreground group
                    // is then the shell's own; a job in the foreground (the
                    // `set_foreground` processes) takes the group over.
                    "pane.process_info" => {
                        let asked = request["params"]["pane_id"].as_str();
                        let pane = asked.unwrap_or(FOCUSED_PANE);
                        let known = pane == FOCUSED_PANE
                            || listed_panes
                                .lock()
                                .unwrap()
                                .iter()
                                .any(|p| p["pane_id"] == pane);
                        if !known {
                            let response = json!({"id":request["id"],"error":{"code":"pane_not_found","message":format!("pane {pane} not found")}});
                            let _ = stream.write_all(format!("{response}\n").as_bytes());
                            continue;
                        }
                        let running = running.lock().unwrap().clone();
                        let shell = json!({"pid":SHELL_PID,"name":"zsh","argv":["/usr/bin/zsh"]});
                        let (processes, group) = if asked.is_none() || running.is_empty() {
                            (vec![shell], json!(SHELL_PID))
                        } else {
                            let group = running[0]["pid"].clone();
                            (running, group)
                        };
                        json!({"type":"process_info","process_info":{"pane_id":pane,"shell_pid":SHELL_PID,"foreground_process_group_id":group,"foreground_processes":processes}})
                    }
                    "workspace.close" | "pane.close" | "agent.start" | "agent.prompt"
                    | "agent.send_keys" | "agent.wait" => json!({"type":"ok"}),
                    other => {
                        let response = json!({"id":request["id"],"error":{"code":"not_found","message":format!("unexpected method {other}")}});
                        let _ = stream.write_all(format!("{response}\n").as_bytes());
                        continue;
                    }
                };
                let response = json!({"id":request["id"],"result":result});
                let _ = stream.write_all(format!("{response}\n").as_bytes());
            }
        });
        Self {
            path,
            requests,
            panes,
            foreground,
            failing,
            hold_pane_list,
            lag: std::sync::Mutex::new(AGENT_REPORT_LAG),
            stop,
            worker: Some(worker),
        }
    }

    fn pause_next_pane_list(&self) -> mpsc::Sender<()> {
        let (release, gate) = mpsc::channel();
        *self.hold_pane_list.lock().unwrap() = Some(gate);
        release
    }

    /// The processes in the foreground of a pane `process_info` is asked
    /// about; empty means the pane's shell has the terminal (idle).
    pub(super) fn set_foreground(&self, processes: Vec<Value>) {
        *self.foreground.lock().unwrap() = processes;
    }

    /// Forget the requests received so far (e.g. the daemon's own startup
    /// `ping` from `status`), so a later assertion sees only what follows.
    pub(super) fn drain(&self) {
        while self
            .requests
            .recv_timeout(Duration::from_millis(200))
            .is_ok()
        {}
    }

    /// Answer every later request for one of `methods` with an error.
    pub(super) fn fail(&self, methods: &[&str]) {
        *self.failing.lock().unwrap() = methods.iter().map(|m| m.to_string()).collect();
    }

    pub(super) fn set_panes(&self, panes: Vec<Value>) {
        *self.panes.lock().unwrap() = panes;
    }

    /// `pane.list` shows `panes` from `delay` from now on: herdr identifies
    /// an agent only once the agent reports to it, which can come after the
    /// agent registered with the daemon.
    pub(super) fn set_panes_after(&self, delay: Duration, panes: Vec<Value>) {
        let listed = self.panes.clone();
        thread::spawn(move || {
            thread::sleep(delay);
            *listed.lock().unwrap() = panes;
        });
    }

    /// The agent in the foreground exits, as herdr 0.9.5 reports it: the
    /// shell has the terminal back at once, but `pane.list` keeps the agent
    /// and its session for a moment (the lag), then shows `after`.
    fn agent_exits(&self, after: Vec<Value>) {
        self.set_foreground(vec![]);
        let panes = self.panes.clone();
        let lag = *self.lag.lock().unwrap();
        thread::spawn(move || {
            thread::sleep(lag);
            *panes.lock().unwrap() = after;
        });
    }

    fn set_lag(&self, lag: Duration) {
        *self.lag.lock().unwrap() = lag;
    }

    pub(super) fn request(&self, method: &str) -> Value {
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        loop {
            let request = self
                .requests
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("Herdr method before deadline");
            if request["method"] == method {
                return request;
            }
        }
    }
}

impl Drop for Herdr {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn pane_plugin(fixture: &Fixture, id: &str, pane: &str) -> Peer {
    let mut plugin = fixture.session(id);
    plugin.ok(json!({"op":"register","session":{"id":id,"name":id,"cwd":"/fixture/project","status":"busy","pid":std::process::id(),"herdr_pane_id":pane,"caps":["read_receipts","idle_state_v1"]}}));
    plugin
}

#[test]
fn herdr_overlay_marks_stale_and_missing_pi_offline_without_replacing_provider_status() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    herdr.set_panes(vec![
        json!({"pane_id":"w1:p1","workspace_id":"w1","agent":"pi","agent_status":"working","agent_session":{"agent":"pi","kind":"id","value":"new"}}),
        json!({"pane_id":"w1:p2","workspace_id":"w1","agent":"pi","agent_status":"working","agent_session":{"agent":"pi","kind":"path","value":"/tmp/2026-10-21T00-00-00Z_current.jsonl"}}),
        json!({"pane_id":"w1:p3","workspace_id":"w1","agent":"pi","agent_status":"working"}),
    ]);
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(&[], &[("HERDR_SOCKET_PATH", &path)]);
    let _old = pane_plugin(&fixture, "old", "w1:p1");
    let _gone = pane_plugin(&fixture, "gone", "w1:p-gone");
    let _current = pane_plugin(&fixture, "current", "w1:p2");
    let _unidentified = pane_plugin(&fixture, "unidentified", "w1:p3");
    let _terminal = fixture.plugin("terminal", "idle");
    let rows = fixture.sessions();
    let row = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(
        row("pi/old")["status"],
        "offline",
        "stale registration: {rows:?}"
    );
    assert_eq!(row("pi/gone")["status"], "offline");
    assert_eq!(row("pi/current")["status"], "busy");
    assert_eq!(row("pi/current")["herdr_status"], "working");
    assert_eq!(row("pi/current")["herdr_workspace_id"], "w1");
    assert_eq!(row("pi/unidentified")["status"], "busy");
    assert_eq!(row("pi/terminal")["status"], "idle");

    let _new = pane_plugin(&fixture, "new", "w1:p1");
    let rows = fixture.sessions();
    assert_eq!(
        rows.iter().find(|r| r["id"] == "pi/old").unwrap()["status"],
        "offline"
    );
    let current = rows.iter().find(|r| r["id"] == "pi/new").unwrap();
    assert_eq!(current["status"], "busy");
    assert_eq!(current["herdr_status"], "working");

    herdr.set_panes(vec![]);
    assert_eq!(
        fixture
            .sessions()
            .iter()
            .find(|r| r["id"] == "pi/new")
            .unwrap()["status"],
        "offline"
    );
}

#[test]
fn herdr_overlay_lists_unbound_pi_and_identified_offline_codex_with_machine_identity() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    let thread = "01a0a6c0-8869-7932-a922-c67a0a8a56a1";
    let native = super::native::CodexPeer::owned_catalog(&fixture);
    let native_path = native.path.to_str().unwrap().to_string();
    herdr.set_panes(vec![
        json!({"pane_id":"w1:p1","workspace_id":"w1","label":"Unregistered Pi","cwd":"/fixture/pi","agent":"pi","agent_status":"working","agent_session":{"agent":"pi","kind":"id","value":"unregistered"}}),
        json!({"pane_id":"w1:p2","workspace_id":"w1","foreground_cwd":"/fixture/codex","agent":"codex","agent_status":"working","agent_session":{"agent":"codex","kind":"path","value":format!("/tmp/rollout-2026-09-16T04-27-10-{thread}.jsonl")}}),
        json!({"pane_id":"w1:p3","workspace_id":"w1","agent":"codex","agent_status":"idle","agent_session":{"agent":"codex","kind":"id","value":thread}}),
        json!({"pane_id":"w1:p4","workspace_id":"w1","agent":"codex","agent_status":"idle"}),
        json!({"pane_id":"w1:p5","workspace_id":"w1","cwd":"/fixture/shell"}),
        json!({"pane_id":"w1:p6","workspace_id":"w1","agent":"codex","agent_status":"working","agent_session":{"agent":"codex","kind":"id","value":"desktop-A"}}),
        json!({"pane_id":"w1:p7","workspace_id":"w1","agent":"codex","agent_status":"working","agent_session":{"agent":"codex","kind":"id","value":"desktop-A"}}),
    ]);
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(
        &[],
        &[
            ("HERDR_SOCKET_PATH", &path),
            ("CODEX_APP_SERVER_SOCK", &native_path),
        ],
    );
    // The herdr overlay publishes a provisional codex/desktop-A row (no
    // name) before the native provider finishes its first sync; wait for
    // the enriched native row so the listing below observes discovery.
    fixture.wait_session_field("codex/desktop-A", "name", "Codex fixture");
    let _plugin = fixture.plugin("local", "idle");
    let mut cli = fixture.connect();
    let listed = cli.ok(json!({"op":"list","all":true}));
    let rows = listed["sessions"].as_array().unwrap();
    let pi = rows
        .iter()
        .find(|r| r["id"] == "w1:p1")
        .expect("unbound Pi pane in list all");
    assert_eq!(pi["name"], "Unregistered Pi");
    assert_eq!(pi["harness"], "pi");
    assert_eq!(pi["cwd"], "/fixture/pi");
    assert_eq!(pi["herdr_pane_id"], "w1:p1");
    assert_eq!(pi["herdr_workspace_id"], "w1");
    assert_eq!(pi["herdr_status"], "working");
    assert_eq!(pi["all"], true);
    assert_eq!(pi["machine_name"], "fixture-host");
    assert!(pi["machine_id"].as_str().is_some_and(|s| !s.is_empty()));
    let id = format!("codex/{thread}");
    let codex = rows.iter().filter(|r| r["id"] == id).collect::<Vec<_>>();
    assert_eq!(
        codex.len(),
        1,
        "same thread in two panes must not duplicate: {rows:?}"
    );
    assert_eq!(codex[0]["status"], "offline");
    assert_eq!(codex[0]["harness"], "codex");
    assert_eq!(codex[0]["cwd"], "/fixture/codex");
    assert_eq!(codex[0]["herdr_pane_id"], "w1:p2");
    assert_eq!(codex[0]["herdr_status"], "working");
    assert_eq!(codex[0]["machine_id"], pi["machine_id"]);
    assert_eq!(codex[0]["machine_name"], pi["machine_name"]);
    let loaded = rows
        .iter()
        .filter(|r| r["id"] == "codex/desktop-A")
        .collect::<Vec<_>>();
    assert_eq!(
        loaded.len(),
        1,
        "loaded thread must not duplicate across panes"
    );
    assert_eq!(loaded[0]["name"], "Codex fixture");
    assert_eq!(
        loaded[0]["status"], "idle",
        "native provider status must win"
    );
    assert_eq!(loaded[0]["herdr_status"], "working");
    assert_eq!(
        rows.len(),
        4,
        "unidentified Codex and shell panes are not rows: {rows:?}"
    );
    let normal = fixture.sessions();
    assert!(!normal.iter().any(|r| r["id"] == "w1:p1"));
    assert!(normal
        .iter()
        .any(|r| r["id"] == id && r["status"] == "offline"));
    cli.ok(json!({"op":"agent_prompt","to":id,"body":"offline thread pane prompt"}));
    assert_eq!(herdr.request("agent.prompt")["params"]["target"], "w1:p2");
}

#[test]
fn herdr_workspace_list_create_and_close_map_protocol_fields_without_ui() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(&[], &[("HERDR_SOCKET_PATH", &path)]);
    let mut cli = fixture.connect();
    let list = cli.ok(json!({"op":"workspace_list"}));
    assert!(
        list["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["id"] == "ws-one"
                && w["name"] == "Project"
                && w["cwd"] == "/fixture/project"),
        "workspace projection lost fields: {list}"
    );
    let created =
        cli.ok(json!({"op":"workspace_create","name":"New workspace","cwd":"/fixture/new"}));
    assert_eq!(created["pane_id"], "pane-new");
    assert!(created["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["id"] == "ws-new"));
    let request = herdr.request("workspace.create");
    assert_eq!(request["params"]["label"], "New workspace");
    assert_eq!(request["params"]["cwd"], "/fixture/new");
    cli.ok(json!({"op":"workspace_close","to":"ws-new"}));
    assert_eq!(
        herdr.request("workspace.close")["params"]["workspace_id"],
        "ws-new"
    );
}

#[test]
fn herdr_session_create_prompt_keys_read_wait_and_close_use_native_methods() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(&[], &[("HERDR_SOCKET_PATH", &path)]);
    let _pane = pane_plugin(&fixture, "pi-pane", "pane-one");
    let mut created_plugin = fixture.session("pi-created");
    created_plugin.ok(json!({"op":"register","session":{"id":"pi-created","name":"Created Pi","cwd":"/fixture/new","status":"idle","pid":std::process::id(),"herdr_pane_id":"pane-new","caps":["read_receipts","idle_state_v1"]}}));
    let mut cli = fixture.connect();
    let created=cli.ok(json!({"op":"session_create","name":"Created Pi","cwd":"/fixture/new","agent":"pi","workspace":"ws-one","args":["--offline"]}));
    assert_eq!(created["pane_id"], "pane-new");
    assert_eq!(created["session_id"], "pi/pi-created");
    assert_eq!(created["name"], "Created Pi");
    let started = herdr.request("agent.start");
    assert_eq!(started["params"]["kind"], "pi");
    assert_eq!(
        started["params"]["args"],
        json!(["--name", "Created Pi", "--offline"]),
        "the session name must reach the agent, not only the Herdr label"
    );
    cli.ok(json!({"op":"agent_prompt","to":"pi/pi-pane","body":"pane prompt","wait":true,"until":"idle","timeout_ms":1234}));
    let prompt = herdr.request("agent.prompt");
    assert_eq!(prompt["params"]["target"], "pane-one");
    assert_eq!(prompt["params"]["text"], "pane prompt");
    assert_eq!(prompt["params"]["wait"]["until"], json!(["idle"]));
    assert_eq!(prompt["params"]["wait"]["timeout_ms"], 1234);
    cli.ok(json!({"op":"agent_keys","to":"pi/pi-pane","keys":["Ctrl+C","Enter"]}));
    assert_eq!(
        herdr.request("agent.send_keys")["params"]["keys"],
        json!(["Ctrl+C", "Enter"])
    );
    let read = cli.ok(json!({"op":"agent_read","to":"pi/pi-pane","source":"visible","lines":12}));
    assert_eq!(read["text"], "pane output\n世界");
    let request = herdr.request("agent.read");
    assert_eq!(request["params"]["target"], "pane-one");
    assert_eq!(request["params"]["source"], "visible");
    assert_eq!(request["params"]["lines"], 12);
    assert_eq!(request["params"]["strip_ansi"], true);
    cli.ok(json!({"op":"agent_wait","to":"pi/pi-pane","until":"blocked","timeout_ms":2345}));
    let wait = herdr.request("agent.wait");
    assert_eq!(wait["params"]["until"], json!(["blocked"]));
    assert_eq!(wait["params"]["timeout_ms"], 2345);
    cli.ok(json!({"op":"session_close","to":"pi/pi-pane"}));
    assert_eq!(herdr.request("pane.close")["params"]["pane_id"], "pane-one");
}

#[test]
fn herdr_session_create_waits_for_the_agent_registration_not_the_pane_placeholder() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(&[], &[("HERDR_SOCKET_PATH", &path)]);
    let fixture = &fixture;
    std::thread::scope(|scope| {
        // The agent registers only after Herdr already lists its pane, as a
        // real pi does a few seconds after `agent.start`.
        let late = scope.spawn(move || {
            thread::sleep(Duration::from_millis(800));
            let mut plugin = fixture.session("pi-created");
            plugin.ok(json!({"op":"register","session":{"id":"pi-created","name":"Created Pi","cwd":"/fixture/new","status":"idle","pid":std::process::id(),"herdr_pane_id":"pane-new","caps":["read_receipts","idle_state_v1"]}}));
            plugin
        });
        let mut cli = fixture.connect();
        let created = cli.ok(json!({"op":"session_create","name":"Created Pi","cwd":"/fixture/new","agent":"pi","workspace":"ws-one"}));
        assert_eq!(
            created["session_id"], "pi/pi-created",
            "session_create answered with the pane placeholder before the agent registered: {created}"
        );
        assert_eq!(created["name"], "Created Pi");
        let _plugin = late.join().unwrap();
    });
}

#[test]
fn herdr_session_create_keeps_an_explicit_agent_name_and_refuses_flag_like_names() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(&[], &[("HERDR_SOCKET_PATH", &path)]);
    let _created = pane_plugin(&fixture, "pi-created", "pane-new");
    let mut cli = fixture.connect();
    for args in [json!(["--name", "Own"]), json!(["-n", "Own"])] {
        cli.ok(json!({"op":"session_create","name":"Label","cwd":"/fixture/new","agent":"pi","workspace":"ws-one","args":args}));
        assert_eq!(
            herdr.request("agent.start")["params"]["args"],
            args,
            "an explicit agent --name was overridden or duplicated"
        );
    }
    herdr.drain();
    for agent in ["pi", "claude", "agy"] {
        cli.reject(
            json!({"op":"session_create","name":"--dangerously-skip-permissions","cwd":"/fixture/new","agent":agent,"workspace":"ws-one"}),
            "must not start with '-'",
        );
    }
    assert_no_herdr_method(&herdr, &["workspace.create", "tab.create", "agent.start"]);
}

/// agy never registers, so a local add answers with the pane id. The
/// `session` commands take that id; `send` has no way to deliver to it.
#[test]
fn herdr_create_admits_agy_locally_and_answers_with_its_pane() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    herdr.set_panes(vec![
        json!({"pane_id":"pane-new","workspace_id":"ws-one","cwd":"/fixture/new","label":"agy-label","agent":"agy","agent_status":"blocked"}),
    ]);
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(&[], &[("HERDR_SOCKET_PATH", &path)]);
    let mut cli = fixture.connect();
    for op in ["session_create", "workspace_create"] {
        let created =
            cli.ok(json!({"op":op,"name":"agy-label","cwd":"/fixture/new","agent":"agy"}));
        assert_eq!(created["pane_id"], "pane-new", "{op}: {created}");
        assert_eq!(created["session_id"], "pane-new", "{op}: {created}");
        let started = herdr.request("agent.start");
        assert_eq!(started["params"]["kind"], "agy", "{op}");
        assert_eq!(started["params"]["name"], "agy-label", "{op}");
    }
    cli.ok(json!({"op":"agent_read","to":"pane-new"}));
    assert_eq!(herdr.request("agent.read")["params"]["target"], "pane-new");
    cli.ok(json!({"op":"agent_keys","to":"pane-new","keys":["Enter"]}));
    assert_eq!(
        herdr.request("agent.send_keys")["params"]["target"],
        "pane-new"
    );
    cli.reject(
        json!({"op":"send","to":"pane-new","body":"hello"}),
        "unsupported session harness",
    );
}

#[test]
fn herdr_session_create_passes_agy_args_through_without_a_name_flag() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(&[], &[("HERDR_SOCKET_PATH", &path)]);
    let mut cli = fixture.connect();
    let args = json!(["--model", "gemini-3.5-flash", "--mode", "plan"]);
    cli.ok(json!({"op":"session_create","name":"agy-label","cwd":"/fixture/new","agent":"agy","workspace":"ws-one","args":args}));
    let started = herdr.request("agent.start");
    assert_eq!(started["params"]["args"], args, "agy has no --name flag");
}

/// `session add` whose agent fails to start leaves no pane behind, and says
/// so; when the cleanup fails too, the error names the pane left open.
#[test]
fn herdr_session_create_closes_its_pane_when_the_agent_fails_to_start() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(&[], &[("HERDR_SOCKET_PATH", &path)]);
    let mut cli = fixture.connect();
    let add = json!({"op":"session_create","name":"Broken","cwd":"/fixture/new","agent":"pi","workspace":"ws-one"});
    herdr.fail(&["agent.start"]);
    let reply = cli.reject(add.clone(), "closed pane pane-new");
    assert!(
        reply["error"].as_str().unwrap().contains("agent.start"),
        "{reply}"
    );
    assert_eq!(herdr.request("pane.close")["params"]["pane_id"], "pane-new");
    herdr.fail(&["agent.start", "pane.close"]);
    cli.reject(add, "pane pane-new is left open");
}

fn probe_pane() -> Value {
    json!({"pane_id":"w1:p6","workspace_id":"w1","cwd":"/fixture/new","label":"v2-probe","agent":"pi","agent_status":"idle","agent_session":{"source":"native","agent":"pi","kind":"session_id","value":"probe"}})
}

/// Runs `session rm <to>` against a pi that exits on the ctrl+c, as a real
/// one does: its registration drops and Herdr shows `after` in the pane.
fn rm_while_the_agent_exits(
    fixture: &Fixture,
    herdr: &Herdr,
    plugin: Peer,
    to: &str,
    after: Vec<Value>,
) -> Value {
    std::thread::scope(|scope| {
        let rm = scope.spawn(move || {
            fixture
                .connect()
                .call(json!({"op":"session_close","to":to}))
        });
        assert_eq!(
            herdr.request("agent.send_keys")["params"],
            json!({"target":"w1:p6","keys":["ctrl+c"]})
        );
        drop(plugin);
        fixture.wait_absent("pi/probe");
        herdr.agent_exits(after);
        rm.join().unwrap()
    })
}

/// Assert no request with any of `methods` reaches Herdr within the window.
pub(super) fn assert_no_herdr_method(herdr: &Herdr, methods: &[&str]) {
    let deadline = Instant::now() + Duration::from_millis(500);
    while let Ok(request) = herdr
        .requests
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        assert!(
            !methods.contains(&request["method"].as_str().unwrap_or_default()),
            "a refused session rm reached Herdr: {request}"
        );
    }
}

/// `session rm` with the id `session add` returned stops the agent and closes
/// its pane, although the agent's registration is gone once it exits.
#[test]
fn herdr_session_rm_by_intercom_id_closes_the_pane_after_the_agent_exits() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    herdr.set_panes(vec![probe_pane()]);
    herdr.set_foreground(vec![json!({"pid":4242,"name":"pi"})]);
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(&[], &[("HERDR_SOCKET_PATH", &path)]);
    let plugin = pane_plugin(&fixture, "probe", "w1:p6");
    fixture.wait_session("pi/probe");
    let shell = json!({"pane_id":"w1:p6","workspace_id":"w1","cwd":"/fixture/new"});
    let reply = rm_while_the_agent_exits(&fixture, &herdr, plugin, "pi/probe", vec![shell]);
    assert_eq!(
        reply["ok"], true,
        "rm by intercom id failed after stopping the agent: {reply}"
    );
    assert_eq!(herdr.request("pane.close")["params"]["pane_id"], "w1:p6");
}

/// The pane id works the same way; an unknown id fails with no side effect;
/// and a pane another agent took over while this one stopped is left open
/// with an error that says the agent was already stopped.
#[test]
fn herdr_session_rm_by_pane_id_unknown_id_and_reassigned_pane() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    herdr.set_panes(vec![probe_pane()]);
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(&[], &[("HERDR_SOCKET_PATH", &path)]);
    let mut cli = fixture.connect();

    cli.reject(
        json!({"op":"session_close","to":"pi/no-such-session"}),
        "unknown session",
    );
    assert_no_herdr_method(&herdr, &["agent.send_keys", "pane.close"]);

    herdr.set_foreground(vec![json!({"pid":4242,"name":"pi"})]);
    let plugin = pane_plugin(&fixture, "probe", "w1:p6");
    fixture.wait_session("pi/probe");
    let shell = json!({"pane_id":"w1:p6","workspace_id":"w1","cwd":"/fixture/new"});
    let reply = rm_while_the_agent_exits(&fixture, &herdr, plugin, "w1:p6", vec![shell]);
    assert_eq!(reply["ok"], true, "rm by pane id failed: {reply}");
    assert_eq!(herdr.request("pane.close")["params"]["pane_id"], "w1:p6");

    herdr.set_panes(vec![probe_pane()]);
    herdr.set_foreground(vec![json!({"pid":4242,"name":"pi"})]);
    let plugin = pane_plugin(&fixture, "probe", "w1:p6");
    fixture.wait_session("pi/probe");
    let other = json!({"pane_id":"w1:p6","workspace_id":"w1","agent":"pi","agent_status":"busy","agent_session":{"agent":"pi","kind":"session_id","value":"other-agent"}});
    let reply = rm_while_the_agent_exits(&fixture, &herdr, plugin, "pi/probe", vec![other]);
    assert_ne!(reply["ok"], true, "closed a pane another agent took over");
    let error = reply["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("ctrl+c") && error.contains("w1:p6"),
        "the error hides that the agent was already stopped: {reply}"
    );
    assert_no_herdr_method(&herdr, &["pane.close"]);
}

fn register_in_pane(fixture: &Fixture, id: &str, name: &str, pane: &str) -> Peer {
    let mut plugin = fixture.session(id);
    plugin.ok(json!({"op":"register","session":{"id":id,"name":name,"cwd":"/fixture/project","status":"busy","herdr_pane_id":pane,"caps":["read_receipts","idle_state_v1"]}}));
    plugin
}

/// `session rm worker`: once the stopped agent's registration drops, the name
/// resolves to another session in another pane. That pane is not the one
/// stopped and is never touched; the stopped agent's own pane is closed.
#[test]
fn herdr_session_rm_by_name_never_acts_on_the_pane_the_name_moved_to() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    let other_pane = json!({"pane_id":"w1:p7","workspace_id":"w1","cwd":"/fixture/new","agent":"pi","agent_status":"idle","agent_session":{"source":"native","agent":"pi","kind":"session_id","value":"other"}});
    herdr.set_panes(vec![probe_pane(), other_pane.clone()]);
    herdr.set_foreground(vec![json!({"pid":4242,"name":"pi"})]);
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(&[], &[("HERDR_SOCKET_PATH", &path)]);
    let plugin = register_in_pane(&fixture, "probe", "worker", "w1:p6");
    fixture.wait_session("pi/probe");
    let fixture = &fixture;
    let (reply, _other) = std::thread::scope(|scope| {
        let rm = scope.spawn(move || {
            fixture
                .connect()
                .call(json!({"op":"session_close","to":"worker"}))
        });
        assert_eq!(
            herdr.request("agent.send_keys")["params"],
            json!({"target":"w1:p6","keys":["ctrl+c"]})
        );
        drop(plugin);
        fixture.wait_absent("pi/probe");
        let other = register_in_pane(fixture, "other", "worker", "w1:p7");
        fixture.wait_session("pi/other");
        let shell = json!({"pane_id":"w1:p6","workspace_id":"w1","cwd":"/fixture/new"});
        herdr.agent_exits(vec![shell, other_pane]);
        (rm.join().unwrap(), other)
    });
    assert_eq!(reply["ok"], true, "{reply}");
    let deadline = Instant::now() + Duration::from_millis(500);
    while let Ok(request) = herdr
        .requests
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        assert!(
            request["params"]["target"] != "w1:p7" && request["params"]["pane_id"] != "w1:p7",
            "session rm acted on the pane its name moved to: {request}"
        );
    }
}

/// After the agent exits, its pane is left open while the user runs a
/// process in it: `session rm` neither sends ctrl+d nor closes it.
#[test]
fn herdr_session_rm_leaves_a_pane_with_a_foreground_process_open() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    herdr.set_panes(vec![probe_pane()]);
    herdr.set_foreground(vec![json!({"pid":4242,"name":"pi"})]);
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(&[], &[("HERDR_SOCKET_PATH", &path)]);
    let plugin = pane_plugin(&fixture, "probe", "w1:p6");
    fixture.wait_session("pi/probe");
    let fixture = &fixture;
    let reply = std::thread::scope(|scope| {
        let rm = scope.spawn(move || {
            fixture
                .connect()
                .call(json!({"op":"session_close","to":"pi/probe"}))
        });
        assert_eq!(
            herdr.request("agent.send_keys")["params"],
            json!({"target":"w1:p6","keys":["ctrl+c"]})
        );
        drop(plugin);
        fixture.wait_absent("pi/probe");
        herdr.set_panes(vec![
            json!({"pane_id":"w1:p6","workspace_id":"w1","cwd":"/fixture/new"}),
        ]);
        herdr.set_foreground(vec![json!({"pid":4343,"name":"vim"})]);
        rm.join().unwrap()
    });
    assert_ne!(reply["ok"], true, "{reply}");
    assert!(
        reply["error"]
            .as_str()
            .unwrap_or_default()
            .contains("foreground"),
        "{reply}"
    );
    assert_no_herdr_method(&herdr, &["agent.send_keys", "pane.close"]);
}

/// pi does not exit on one ctrl+c (herdr 0.9.5 with pi 1.5.2: still running
/// 3s later) but exits on ctrl+d in about 0.06s. `session rm` sends a pi its
/// ctrl+d after a short wait, and closes the pane as soon as pi is gone.
#[test]
fn herdr_session_rm_gives_a_pi_ctrl_d_soon_and_closes_once_it_exits() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    herdr.set_panes(vec![probe_pane()]);
    herdr.set_foreground(vec![json!({"pid":4242,"name":"pi"})]);
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(&[], &[("HERDR_SOCKET_PATH", &path)]);
    let plugin = pane_plugin(&fixture, "probe", "w1:p6");
    fixture.wait_session("pi/probe");
    let fixture = &fixture;
    let reply = std::thread::scope(|scope| {
        let rm = scope.spawn(move || {
            fixture
                .connect()
                .call(json!({"op":"session_close","to":"pi/probe"}))
        });
        assert_eq!(
            herdr.request("agent.send_keys")["params"],
            json!({"target":"w1:p6","keys":["ctrl+c"]})
        );
        let after_ctrl_c = Instant::now();
        assert_eq!(
            herdr.request("agent.send_keys")["params"],
            json!({"target":"w1:p6","keys":["ctrl+d"]})
        );
        let waited = after_ctrl_c.elapsed();
        assert!(
            waited < Duration::from_secs(6),
            "ctrl+d came {waited:?} after ctrl+c"
        );
        // pi exits on the ctrl+d: its registration drops and its shell has
        // the terminal again.
        drop(plugin);
        fixture.wait_absent("pi/probe");
        herdr.agent_exits(vec![
            json!({"pane_id":"w1:p6","workspace_id":"w1","cwd":"/fixture/new"}),
        ]);
        let exited = Instant::now();
        let reply = rm.join().unwrap();
        assert!(
            exited.elapsed() < Duration::from_secs(3),
            "session rm took {:?} to notice that pi exited",
            exited.elapsed()
        );
        reply
    });
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(herdr.request("pane.close")["params"]["pane_id"], "w1:p6");
}

/// herdr still lists the stopped pi after the bounded wait for its report to
/// clear: the same agent (same session id as before the keys) with its shell
/// back in the foreground is that stale report, and the pane is closed.
#[test]
fn herdr_session_rm_closes_a_pane_whose_stale_report_names_the_stopped_agent() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    herdr.set_panes(vec![probe_pane()]);
    herdr.set_foreground(vec![json!({"pid":4242,"name":"pi"})]);
    herdr.set_lag(Duration::from_secs(20));
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(&[], &[("HERDR_SOCKET_PATH", &path)]);
    let plugin = pane_plugin(&fixture, "probe", "w1:p6");
    fixture.wait_session("pi/probe");
    let shell = json!({"pane_id":"w1:p6","workspace_id":"w1","cwd":"/fixture/new"});
    let reply = rm_while_the_agent_exits(&fixture, &herdr, plugin, "pi/probe", vec![shell]);
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(herdr.request("pane.close")["params"]["pane_id"], "w1:p6");
}

/// The user starts a command in the pane the moment pi exits (seen on real
/// herdr: `sleep 300` took the foreground 0.01s after pi died, and herdr
/// kept listing pi while it ran). The pane is left open at once, and the
/// error says what is true: pi was stopped, something else runs there.
#[test]
fn herdr_session_rm_leaves_the_pane_at_once_when_a_command_takes_the_foreground() {
    let mut fixture = Fixture::new();
    let herdr = Herdr::new(&fixture);
    herdr.set_panes(vec![probe_pane()]);
    herdr.set_foreground(vec![json!({"pid":4242,"name":"pi"})]);
    let path = herdr.path.to_str().unwrap().to_string();
    fixture.start_with(&[], &[("HERDR_SOCKET_PATH", &path)]);
    let plugin = pane_plugin(&fixture, "probe", "w1:p6");
    fixture.wait_session("pi/probe");
    let fixture = &fixture;
    let (reply, after_exit) = std::thread::scope(|scope| {
        let rm = scope.spawn(move || {
            fixture
                .connect()
                .call(json!({"op":"session_close","to":"pi/probe"}))
        });
        herdr.request("agent.send_keys");
        assert_eq!(
            herdr.request("agent.send_keys")["params"],
            json!({"target":"w1:p6","keys":["ctrl+d"]})
        );
        // pi exits on the ctrl+d and the user's command takes the terminal;
        // herdr keeps listing pi meanwhile (the pane list is not changed).
        drop(plugin);
        herdr.set_foreground(vec![json!({"pid":5555,"name":"sleep"})]);
        let exited = Instant::now();
        fixture.wait_absent("pi/probe");
        (rm.join().unwrap(), exited.elapsed())
    });
    assert_ne!(reply["ok"], true, "{reply}");
    let error = reply["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("ctrl+d") && error.contains("foreground"),
        "{reply}"
    );
    assert!(!error.contains("another agent"), "{reply}");
    assert!(
        after_exit < Duration::from_secs(2),
        "decided {after_exit:?} after pi exited"
    );
    assert_no_herdr_method(&herdr, &["agent.send_keys", "pane.close"]);
}

#[test]
fn mesh_answers_ping_while_idle_subscribe_waits_for_local_ipc() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    let herdr = Herdr::new(&root);
    mesh::provision_root(&root, "rooty");
    mesh::join_from(&root, &leaf, "leaf");
    mesh::configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start_with(&[], &[("HERDR_SOCKET_PATH", herdr.path.to_str().unwrap())]);
    let addr = mesh::wait_listening(&root);
    herdr.drain();
    let rt = mesh::mesh_rt();
    let mut established = mesh::dial_on(&rt, mesh::local_identity(&leaf), &addr, 0).unwrap();
    let release = herdr.pause_next_pane_list();
    rt.block_on(established.send_text(
        r#"{"type":"idle_subscribe","id":"idle-rpc","session_id":"pi/target","watcher":"pi/watcher","subscription_id":"db7bf8bb-2098-496f-80c6-d64122748d95"}"#,
    )).unwrap();
    loop {
        let call = herdr.requests.recv_timeout(Duration::from_secs(3)).unwrap();
        if call["method"] == "pane.list" {
            break;
        }
    }
    let result = rt.block_on(async {
        tokio::time::timeout(Duration::from_millis(750), established.send_ping()).await
    });
    drop(release);
    assert!(
        matches!(result, Ok(Ok(()))),
        "idle backend blocked ping: {result:?}"
    );
}

fn start_mesh_root_leaf(root: &mut Fixture, leaf: &mut Fixture, herdr_path: &str) {
    start_mesh_root_leaf_with_other(root, leaf, None, herdr_path);
}

fn start_mesh_root_leaf_with_other(
    root: &mut Fixture,
    leaf: &mut Fixture,
    other: Option<&Fixture>,
    herdr_path: &str,
) {
    mesh::provision_root(root, "rooty");
    mesh::join_from(root, leaf, "leaf");
    if let Some(other) = other {
        // Issuing an invite writes the registry and reloads a running
        // listener. Provision all peers before binding an ephemeral port.
        mesh::join_from(root, other, "other");
    }
    root.config("[mesh]\nlisten = '127.0.0.1:0'\n");
    let path = root.root.join("client.toml");
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("local_only = true", "local_only = false");
    fs::write(&path, text).unwrap();
    root.start_with(&[], &[("HERDR_SOCKET_PATH", herdr_path)]);
    let mut addr = String::new();
    let deadline = root.deadline(TIMEOUT);
    while addr.is_empty() {
        let output = root.run(&["status", "--tools", "--json"]);
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        if let Some(rest) = status["mesh"]["listener"]
            .as_str()
            .and_then(|s| s.strip_prefix("listening "))
        {
            addr = rest.to_string();
            break;
        }
        assert!(deadline.alive(), "mesh listener never bound");
        root.tick_within(&deadline);
    }
    leaf.config(&format!(
        "[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"
    ));
    let path = leaf.root.join("client.toml");
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("local_only = true", "local_only = false");
    fs::write(&path, text).unwrap();
    leaf.start();
    let deadline = leaf.deadline(TIMEOUT);
    loop {
        let output = leaf.run(&["status", "--tools", "--json"]);
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        let peers = status["mesh"]["peers"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if peers
            .iter()
            .any(|p| p["state"].as_str().unwrap_or("").starts_with("connected"))
        {
            return;
        }
        assert!(deadline.alive(), "leaf never connected: {status}");
        leaf.tick_within(&deadline);
        root.tick_within(&deadline);
    }
}

#[test]
fn mesh_herdr_remote_ops_reach_only_local_agent_panes() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let herdr = Herdr::new(&root);
    herdr.set_panes(vec![
        json!({"pane_id":"pane-one","workspace_id":"ws-one","cwd":"/fixture/project","agent":"pi","agent_status":"busy","agent_session":{"source":"native","agent":"pi","kind":"session_id","value":"pi-pane"}}),
        json!({"pane_id":"ws-one:p9","workspace_id":"ws-one","cwd":"/fixture/shell"}),
    ]);
    let herdr_path = herdr.path.to_str().unwrap().to_string();
    start_mesh_root_leaf(&mut root, &mut leaf, &herdr_path);
    let _pane = register_in_pane(&root, "pi-pane", "missing-pane", "pane-one");
    root.let_pass(500);
    leaf.let_pass(500);
    let deadline = leaf.deadline(TIMEOUT);
    loop {
        if leaf.sessions().iter().any(|row| row["id"] == "pi/pi-pane") {
            break;
        }
        assert!(deadline.alive(), "pi/pi-pane never listed on leaf");
        leaf.tick_within(&deadline);
        root.tick_within(&deadline);
    }
    let mut cli = leaf.connect();
    let shell =
        cli.call(json!({"op":"agent_keys","to":"ws-one:p9","keys":["c"],"machine":"rooty"}));
    assert_eq!(
        shell["error"], "unavailable: unknown session \"ws-one:p9\"",
        "typed into a shell pane: {shell}"
    );
    herdr.drain();
    let keys =
        cli.ok(json!({"op":"agent_keys","to":"pi/pi-pane","keys":["Enter"],"machine":"rooty"}));
    assert!(keys.get("error").is_none(), "{keys}");
    assert_eq!(
        herdr.request("agent.send_keys")["params"]["target"],
        "pane-one"
    );

    cli.ok(json!({"op":"agent_keys","to":"pi/pi-pane@rooty","keys":["Enter"]}));
    assert_eq!(
        herdr.request("agent.send_keys")["params"]["target"],
        "pane-one"
    );
    let mut local = root.connect();
    local.ok(json!({"op":"agent_keys","to":"pi/pi-pane","keys":["Enter"]}));
    assert_eq!(
        herdr.request("agent.send_keys")["params"]["target"],
        "pane-one"
    );
    // The directory resolves this alias to pi/pi-pane. Only that canonical
    // ID may cross the mesh.
    local.ok(json!({"op":"agent_keys","to":"missing-pane","keys":["Enter"]}));
    assert_eq!(
        herdr.request("agent.send_keys")["params"]["target"],
        "pane-one"
    );
    cli.ok(json!({"op":"agent_keys","to":"missing-pane","keys":["Enter"]}));
    assert_eq!(
        herdr.request("agent.send_keys")["params"]["target"],
        "pane-one"
    );

    for (to, machine, expected) in [
        (
            "pi/pi-pane@root",
            "rooty",
            "unknown session \"pi/pi-pane@root\"",
        ),
        (
            "pi/pi-pane@rooty",
            "leaf",
            "target \"pi/pi-pane@rooty\" is not on machine \"leaf\"",
        ),
        ("pi/pi-pan@rooty", "", "unknown session \"pi/pi-pan@rooty\""),
        (
            "pi/absent",
            "rooty",
            "unavailable: unknown session \"pi/absent\"",
        ),
        ("missing@rooty", "", "unknown session \"missing@rooty\""),
    ] {
        let refused = cli.call(json!({"op":"agent_keys","to":to,"machine":machine,"keys":["c"]}));
        assert_eq!(refused["error"], expected, "wrong refusal: {refused}");
    }
    let refused = local.call(json!({"op":"agent_keys","to":"pi/absent","keys":["c"]}));
    assert_eq!(
        refused["error"], "unknown session \"pi/absent\"",
        "{refused}"
    );
    assert_no_herdr_method(&herdr, &["agent.send_keys"]);
}

#[test]
fn mesh_wire_targets_never_fall_back_to_herdr_or_idle_names() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    let herdr = Herdr::new(&root);
    herdr.set_panes(vec![
        json!({"pane_id":"pane-one","workspace_id":"ws-one","agent":"pi","agent_session":{"agent":"pi","kind":"session_id","value":"server-id"}}),
        json!({"pane_id":"pane-two","workspace_id":"ws-one","agent":"pi","agent_session":{"agent":"pi","kind":"session_id","value":"missing-id"}}),
    ]);
    mesh::provision_root(&root, "rooty");
    mesh::join_from(&root, &leaf, "leaf");
    mesh::configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start_with(&[], &[("HERDR_SOCKET_PATH", herdr.path.to_str().unwrap())]);
    let addr = mesh::wait_listening(&root);
    let _server = register_in_pane(&root, "server-id", "server", "pane-one");
    let _missing = register_in_pane(&root, "missing-id", "pi/missing", "pane-two");
    let rt = mesh::mesh_rt();
    let mut established = mesh::dial_on(&rt, mesh::local_identity(&leaf), &addr, 0).unwrap();
    let mut wire_call = |op: &str, id: &str, target: &str| {
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(3), async {
                established
                    .send_text(
                        &json!({"type":op,"id":id,"session_id":target,"keys":["c"],
                "watcher":"pi/watcher","subscription_id":uuid::Uuid::new_v4().to_string()})
                        .to_string(),
                    )
                    .await
                    .unwrap();
                loop {
                    let reply: Value =
                        serde_json::from_str(&established.read_text().await.unwrap()).unwrap();
                    if reply["id"] == id && reply["rpc_reply"] == true {
                        break reply;
                    }
                }
            })
            .await
            .unwrap()
        })
    };
    let herdr_substring = wire_call("agent_keys", "substring", "e");
    let herdr_name = wire_call("agent_keys", "name", "pi/missing");
    let idle_substring = wire_call("idle_subscribe", "idle-substring", "e");
    // Idle's local fallback is exact name matching, unlike Herdr's
    // substring fallback. Prove neither form applies on the wire.
    let _exact_name = register_in_pane(&root, "exact-id", "e", "");
    root.wait_session("pi/exact-id");
    let idle_name = wire_call("idle_subscribe", "idle-name", "e");
    assert_eq!(
        herdr_substring["message"], "unknown session \"e\"",
        "{herdr_substring}"
    );
    assert_eq!(
        herdr_name["message"], "unknown session \"pi/missing\"",
        "{herdr_name}"
    );
    assert_eq!(
        idle_substring["message"], "unknown idle target \"e\"",
        "{idle_substring}"
    );
    assert_eq!(
        idle_name["message"], "unknown idle target \"e\"",
        "{idle_name}"
    );
    assert_no_herdr_method(&herdr, &["agent.send_keys"]);
}

#[test]
fn mesh_herdr_explicit_machine_only_resolves_its_own_rows() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let herdr = Herdr::new(&root);
    herdr.set_panes(vec![json!({
        "pane_id":"pane-one","workspace_id":"ws-one","cwd":"/fixture/project","agent":"pi",
        "agent_session":{"source":"native","agent":"pi","kind":"session_id","value":"shared"}
    })]);
    start_mesh_root_leaf(&mut root, &mut leaf, herdr.path.to_str().unwrap());
    let _remote = register_in_pane(&root, "shared", "prod", "pane-one");
    let deadline = leaf.deadline(TIMEOUT);
    while !leaf.sessions().iter().any(|row| {
        row["id"] == "pi/shared" && row["name"] == "prod" && row["machine_id"] == "rooty"
    }) {
        assert!(deadline.alive(), "root session never listed on leaf");
        root.tick_within(&deadline);
        leaf.tick_within(&deadline);
    }
    let _staging = register_in_pane(&leaf, "shared", "staging", "local-pane");
    leaf.wait_session("pi/shared");
    assert!(leaf
        .sessions()
        .iter()
        .any(|row| row["id"] == "pi/shared" && row["name"] == "staging"));

    let mut cli = leaf.connect();
    let wrong_name =
        cli.call(json!({"op":"agent_keys","to":"staging","machine":"rooty","keys":["c"]}));
    assert_eq!(
        wrong_name["error"], "unavailable: unknown session \"staging\"",
        "{wrong_name}"
    );
    assert_no_herdr_method(&herdr, &["agent.send_keys"]);
    cli.ok(json!({"op":"agent_keys","to":"prod","machine":"rooty","keys":["Enter"]}));
    assert_eq!(
        herdr.request("agent.send_keys")["params"],
        json!({"target":"pane-one","keys":["Enter"]})
    );
}

#[test]
fn mesh_herdr_pane_ops_revalidate_ownership_after_reassignment() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let herdr = Herdr::new(&root);
    herdr.set_panes(vec![json!({
        "pane_id":"pane-one","workspace_id":"ws-one","cwd":"/fixture/project","agent":"pi","agent_status":"busy",
        "agent_session":{"source":"native","agent":"pi","kind":"session_id","value":"pi-pane"}
    })]);
    let herdr_path = herdr.path.to_str().unwrap().to_string();
    start_mesh_root_leaf(&mut root, &mut leaf, &herdr_path);
    let _pane = pane_plugin(&root, "pi-pane", "pane-one");
    root.let_pass(500);
    leaf.let_pass(500);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if leaf.sessions().iter().any(|row| row["id"] == "pi/pi-pane") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "pi/pi-pane never listed on leaf: {:?}",
            leaf.sessions()
        );
        leaf.let_pass(250);
        root.let_pass(250);
    }
    let mut cli = leaf.connect();
    cli.ok(json!({"op":"agent_keys","to":"pi/pi-pane","keys":["Enter"],"machine":"rooty"}));
    assert_eq!(
        herdr.request("agent.send_keys")["params"]["target"],
        "pane-one"
    );
    for reassigned in [
        json!({"pane_id":"pane-one","workspace_id":"ws-one","cwd":"/fixture/shell"}),
        json!({
            "pane_id":"pane-one","workspace_id":"ws-one","cwd":"/fixture/project","agent":"pi",
            "agent_session":{"agent":"pi","kind":"session_id","value":"pi-foreign"}
        }),
    ] {
        herdr.set_panes(vec![reassigned]);
        herdr.drain();
        root.let_pass(250);
        leaf.let_pass(250);
        let refused = cli.call(json!({"op":"agent_keys","to":"pi/pi-pane@rooty","keys":["c"]}));
        assert!(
            refused["error"]
                .as_str()
                .is_some_and(|error| error.starts_with("unavailable:")),
            "expected the host to refuse a reassigned pane: {refused}"
        );
        assert_no_herdr_method(&herdr, &["agent.send_keys"]);
    }
}

#[test]
fn mesh_herdr_started_agents_have_no_permission_bypass() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let herdr = Herdr::new(&root);
    let herdr_path = herdr.path.to_str().unwrap().to_string();
    start_mesh_root_leaf(&mut root, &mut leaf, &herdr_path);
    let cwd = root.root.to_str().unwrap().to_string();
    let mut cli = leaf.connect();
    herdr.drain();
    for args in [
        json!(["--dangerously-skip-permissions"]),
        json!(["--permission-mode", "bypassPermissions"]),
    ] {
        let reply = cli.call(json!({
            "op":"session_create","name":"Created Pi","cwd":cwd,"agent":"claude","args":args,"machine":"rooty"
        }));
        assert_ne!(reply["ok"], true, "bypass args accepted: {args} {reply}");
    }
    let deadline = Instant::now() + Duration::from_millis(400);
    while let Ok(request) = herdr
        .requests
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        assert_ne!(
            request["method"], "agent.start",
            "bypass create reached Herdr: {request}"
        );
    }
}

#[test]
fn mesh_herdr_refuses_agy_from_another_machine() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let herdr = Herdr::new(&root);
    let herdr_path = herdr.path.to_str().unwrap().to_string();
    start_mesh_root_leaf(&mut root, &mut leaf, &herdr_path);
    let cwd = root.root.to_str().unwrap().to_string();
    let mut cli = leaf.connect();
    // A regression that reaches Herdr must fail promptly instead of waiting
    // for registration, and must not look like an allowlist refusal.
    herdr.fail(&["agent.start"]);
    herdr.drain();
    for op in ["session_create", "workspace_create"] {
        let reply = cli
            .call(json!({"op":op,"name":"created-agy","cwd":cwd,"agent":"agy","machine":"rooty"}));
        assert_eq!(
            reply["error"], "unavailable: --agent must be pi or claude",
            "{op}: {reply}"
        );
    }
    assert_no_herdr_method(&herdr, &["workspace.create", "tab.create", "agent.start"]);
}

#[test]
fn mesh_herdr_workspace_extend_and_close_only_for_creating_tls_peer() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let mut other = Fixture::new();
    let herdr = Herdr::new(&root);
    let herdr_path = herdr.path.to_str().unwrap().to_string();
    start_mesh_root_leaf_with_other(&mut root, &mut leaf, Some(&other), &herdr_path);
    let output = root.run(&["status", "--tools", "--json"]);
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    let addr = status["mesh"]["listener"]
        .as_str()
        .unwrap()
        .strip_prefix("listening ")
        .unwrap();
    other.config(&format!(
        "[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"
    ));
    let path = other.root.join("client.toml");
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("local_only = true", "local_only = false");
    fs::write(&path, text).unwrap();
    other.start();
    let deadline = other.deadline(TIMEOUT);
    loop {
        let output = other.run(&["status", "--tools", "--json"]);
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        let peers = status["mesh"]["peers"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if peers
            .iter()
            .any(|p| p["state"].as_str().unwrap_or("").starts_with("connected"))
        {
            break;
        }
        assert!(deadline.alive(), "other never connected: {status}");
        other.tick_within(&deadline);
        root.tick_within(&deadline);
        leaf.tick_within(&deadline);
    }
    let cwd = root.root.to_str().unwrap().to_string();
    let mut leaf_cli = leaf.connect();
    herdr.drain();
    let created =
        leaf_cli.ok(json!({"op":"workspace_create","name":"Project","cwd":cwd,"machine":"rooty"}));
    assert!(created.get("error").is_none(), "{created}");
    assert_eq!(
        herdr.request("workspace.create")["params"]["cwd"],
        json!(cwd)
    );
    herdr.set_panes(vec![json!({
        "pane_id":"pane-new","workspace_id":"ws-new","cwd":cwd,"agent":"pi","agent_status":"idle",
        "agent_session":{"agent":"pi","kind":"session_id","value":"pi-created"}
    })]);
    let mut created_session = root.session("pi-created");
    created_session.ok(json!({"op":"register","session":{"id":"pi-created","name":"Created Pi","cwd":cwd,"status":"idle","pid":std::process::id(),"herdr_pane_id":"pane-new","caps":["read_receipts","idle_state_v1"]}}));
    let mut other_cli = other.connect();
    let extend = json!({"op":"session_create","name":"Created Pi","cwd":cwd,"agent":"pi","workspace":"ws-new","machine":"rooty"});
    let foreign_extend = other_cli.call(extend.clone());
    assert_ne!(
        foreign_extend["ok"], true,
        "foreign peer extended the workspace: {foreign_extend}"
    );
    assert_no_herdr_method(&herdr, &["tab.create", "agent.start"]);
    let extended = leaf_cli.ok(extend);
    assert_eq!(extended["pane_id"], "pane-new", "{extended}");
    assert_eq!(extended["session_id"], "pi/pi-created", "{extended}");
    assert_eq!(
        herdr.request("tab.create")["params"]["workspace_id"],
        "ws-new"
    );
    assert_eq!(herdr.request("agent.start")["params"]["kind"], "pi");
    let foreign = other_cli.call(json!({"op":"workspace_close","to":"ws-new","machine":"rooty"}));
    assert_ne!(
        foreign["ok"], true,
        "other closed leaf workspace: {foreign}"
    );
    let own = leaf_cli.ok(json!({"op":"workspace_close","to":"ws-new","machine":"rooty"}));
    assert!(own.get("error").is_none(), "{own}");
    assert_eq!(
        herdr.request("workspace.close")["params"]["workspace_id"],
        "ws-new"
    );
}

#[test]
fn mesh_herdr_workspace_ops_return_to_the_initiator() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let herdr = Herdr::new(&root);
    let herdr_path = herdr.path.to_str().unwrap().to_string();
    start_mesh_root_leaf(&mut root, &mut leaf, &herdr_path);
    let cwd = root.root.to_str().unwrap().to_string();
    let mut cli = leaf.connect();
    herdr.drain();
    let created = cli
        .ok(json!({"op":"workspace_create","name":"Remote project","cwd":cwd,"machine":"rooty"}));
    assert_eq!(created["pane_id"], "pane-new", "{created}");
    assert!(created["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["id"] == "ws-new"));
    assert_eq!(
        herdr.request("workspace.create")["params"]["cwd"],
        json!(cwd)
    );
}

#[test]
fn workspace_list_machine_ignores_case_and_a_trailing_dot_local() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let herdr = Herdr::new(&root);
    let herdr_path = herdr.path.to_str().unwrap().to_string();
    start_mesh_root_leaf(&mut root, &mut leaf, &herdr_path);
    let exact = leaf.run(&["workspace", "list", "--machine", "rooty"]);
    assert_cli_ok(&exact);
    let listed = String::from_utf8_lossy(&exact.stdout).into_owned();
    assert!(
        listed.contains("ws-one"),
        "the root's workspace is not listed: {listed:?}"
    );
    for name in ["Rooty", "rooty.local", "ROOTY.LOCAL"] {
        let output = leaf.run(&["workspace", "list", "--machine", name]);
        assert_cli_ok(&output);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            listed,
            "--machine {name}"
        );
    }
}

/// A session id names that session or nothing: a display name that reads like
/// one never stands in for it.
#[test]
fn idle_subscription_to_an_id_never_falls_through_to_a_name() {
    let mut fixture = Fixture::new();
    fixture.start_clocked();
    let mut watcher = fixture.plugin("watcher", "busy");
    let mut namesake = fixture.plugin("ch_deadbeef", "busy");
    let mut other = fixture.plugin("other", "busy");
    for (plugin, id, name) in [
        (&mut namesake, "ch_deadbeef", "pi/gone"),
        (&mut other, "other", "build@desk"),
    ] {
        plugin.ok(json!({"op":"register","session":{
            "id":id,"name":name,"cwd":"/fixture/project","pid":std::process::id(),
            "status":"busy","caps":["read_receipts","idle_state_v1"],"updated_at":123456789
        }}));
    }

    watcher.reject(
        json!({"op":"subscribe_idle","to":"pi/gone"}),
        "unknown idle target",
    );
    for (plugin, target, session) in [
        (&mut namesake, "pi/ch_deadbeef", "pi/ch_deadbeef"),
        (&mut other, "build@desk", "pi/other"),
    ] {
        let subscribed = watcher.ok(json!({"op":"subscribe_idle","to":target}));
        plugin.ok(json!({"op":"unregister"}));
        // The exit notice goes out on the next maintenance tick.
        fixture.let_pass(IDLE_SETTLED_MS);
        let notice = watcher.event("idle_notice");
        assert_eq!(notice["subscription_id"], subscribed["subscription_id"]);
        assert_eq!(notice["from"], session, "{target}: {notice}");
    }
}
