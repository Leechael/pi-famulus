//! Hosted subagents: the daemon runs a `pi --mode rpc` stand-in and relays JSONL.
#![cfg(unix)]

mod common;

use common::*;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::time::Duration;

const FAKE_PI: &str = r#"
import json, sys, os
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    rid = msg.get("id")
    kind = msg.get("type")
    def reply(data):
        emit({"type": "response", "id": rid, "command": kind, "success": True, "data": data})
    if kind == "get_state":
        reply({
            "sessionId": os.environ.get("PI_FAMULUS_CHILD_ID", "x"),
            "sessionFile": os.environ.get("FAKE_SESSION_FILE", "/tmp/fake-session.jsonl"),
            "isStreaming": False,
            "messageCount": 0,
        })
    elif kind == "prompt":
        reply({"disposition": "started"})
        emit({"type": "agent_start"})
        emit({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": "pong"}]}})
        emit({"type": "agent_end"})
        emit({"type": "agent_settled"})
    elif kind == "abort":
        reply({})
        emit({"type": "agent_settled", "aborted": True})
    else:
        reply({})
"#;

fn spawn_fake(home: &Home, conn: &mut Conn, child_id: &str) -> Value {
    let script = home.path.join("fake-pi.py");
    if !script.exists() {
        fs::write(&script, FAKE_PI).unwrap();
    }
    let session = home.path.join(format!("{child_id}.jsonl"));
    let mut env = task_env();
    env["FAKE_SESSION_FILE"] = json!(session);
    conn.request_ok(json!({
        "type": "agent_spawn",
        "child_id": child_id,
        "run_id": "run_hosted",
        "name": "worker",
        "argv": ["python3", script],
        "cwd": "/tmp",
        "env": env,
    }))
}

#[test]
fn hosted_prompt_is_relayed_and_lookup_sees_the_session() {
    let home = Home::new("hosted-relay");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-host");
    let spawned = spawn_fake(&home, &mut conn, "ch_aabbccdd");
    assert_eq!(spawned["residency"], "warm", "{spawned}");
    // get_state said the child is not streaming, so it is idle rather than stuck in starting.
    assert_eq!(spawned["activity"], "idle", "{spawned}");
    let prompted = conn.request_ok(json!({
        "type": "agent_input",
        "child_id": "ch_aabbccdd",
        "op": "prompt",
        "text": "hi",
        "source": "parent",
    }));
    assert_eq!(prompted["disposition"], "started", "{prompted}");
    let found = conn.request_ok(json!({
        "type": "hosted_lookup",
        "session_id": "ch_aabbccdd",
    }));
    assert_eq!(found["hosted"]["child_id"], "ch_aabbccdd", "{found}");
    assert_eq!(found["hosted"]["residency"], "warm");
}

/// Stands in for pi where it keeps conversations: `--session-id` opens the
/// file of that id in `--session-dir`, else in its own directory, or starts
/// one there.
const KEEPING_PI: &str = r#"
import json, sys, os, glob
args = sys.argv[1:]
child = args[args.index("--session-id") + 1]
where = args[args.index("--session-dir") + 1] if "--session-dir" in args else os.environ["OWN_DIR"]
os.makedirs(where, exist_ok=True)
found = glob.glob(os.path.join(where, "*_" + child + ".jsonl"))
session = found[0] if found else os.path.join(where, "2026-02-02_" + child + ".jsonl")
if not found:
    open(session, "w").write("new")
open(os.environ["ARGS_FILE"], "w").write(json.dumps(args))
for raw in sys.stdin:
    msg = json.loads(raw)
    data = {"sessionFile": session, "sessionId": child, "isStreaming": False}
    sys.stdout.write(json.dumps({"type": "response", "id": msg.get("id"), "success": True, "data": data}) + "\n")
    sys.stdout.flush()
"#;

/// Start `child` with the arguments the extension sends; what its pi was
/// given, and the daemon's answer.
fn spawn_keeping(home: &Home, conn: &mut Conn, child: &str) -> (Vec<String>, Value) {
    let script = home.path.join("keeping-pi.py");
    fs::write(&script, KEEPING_PI).unwrap();
    let args_file = home.path.join(format!("{child}.args"));
    let mut env = task_env();
    env["OWN_DIR"] = json!(home.path.join("pi/sessions/--tmp--"));
    env["ARGS_FILE"] = json!(args_file);
    let spawned = conn.request_ok(json!({
        "type": "agent_spawn",
        "child_id": child,
        "run_id": "run_hosted",
        "name": "worker",
        "argv": ["python3", script, "--mode", "rpc", "--session-id", child],
        "cwd": "/tmp",
        "env": env,
    }));
    let args = serde_json::from_slice(&fs::read(args_file).unwrap()).unwrap();
    (args, spawned)
}

fn session_dir_of(args: &[String]) -> Option<&str> {
    let at = args.iter().position(|a| a == "--session-dir")?;
    args.get(at + 1).map(String::as_str)
}

#[test]
fn a_new_child_writes_in_the_archive_and_is_resumed_there() {
    let home = Home::new("hosted-archive");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-archive");
    let archive = home.path.join("agents/sessions");

    let (args, spawned) = spawn_keeping(&home, &mut conn, "ch_0000000b");
    assert_eq!(session_dir_of(&args), archive.to_str(), "{args:?}");
    let file = archive.join("2026-02-02_ch_0000000b.jsonl");
    assert_eq!(spawned["session_file"], json!(file), "{spawned}");

    conn.request_ok(json!({"type": "agent_park", "child_id": "ch_0000000b"}));
    let (args, spawned) = spawn_keeping(&home, &mut conn, "ch_0000000b");
    assert_eq!(session_dir_of(&args), archive.to_str(), "{args:?}");
    assert_eq!(spawned["session_file"], json!(file), "{spawned}");
}

#[test]
fn a_migrated_childs_conversation_is_found_again() {
    let home = Home::new("hosted-migrated");
    let child = "ch_0000000a";
    let own = home.path.join("pi/sessions/--tmp--");
    fs::create_dir_all(&own).unwrap();
    let old = own.join(format!("2026-01-01_{child}.jsonl"));
    fs::write(&old, "the conversation").unwrap();
    let written = std::time::SystemTime::now() - Duration::from_secs(2 * 3_600);
    let times = fs::File::options().write(true).open(&old).unwrap();
    times.set_modified(written).unwrap();
    fs::create_dir_all(home.path.join("agents")).unwrap();
    let record = json!({
        "child_id": child, "parent_session": "sess-migrated", "run_id": "run_hosted",
        "name": "worker", "token": "t", "argv": ["pi"], "cwd": "/tmp",
        "residency": "parked", "activity": "idle", "driver": "parent",
        "session_file": old, "pi_session_id": child, "cache_expires_at": null,
        "last_text": "",
    });
    fs::write(
        home.path.join(format!("agents/{child}.json")),
        record.to_string(),
    )
    .unwrap();

    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-migrated");
    // The first tick.
    home.advance("gc", 10_000);
    let archive = home.path.join("agents/sessions");
    let new = archive.join(old.file_name().unwrap());
    poll_until(Duration::from_secs(10), || {
        (new.exists() && !old.exists()).then_some(())
    })
    .expect("the file moves to the archive");

    let (args, spawned) = spawn_keeping(&home, &mut conn, child);

    assert_eq!(session_dir_of(&args), archive.to_str(), "{args:?}");
    assert_eq!(spawned["session_file"], json!(new), "{spawned}");
    assert_eq!(fs::read_to_string(&new).unwrap(), "the conversation");
    assert_eq!(fs::read_dir(&archive).unwrap().count(), 1);
}

#[test]
fn a_users_pi_that_opens_a_parked_childs_file_has_it_until_it_leaves() {
    let home = Home::new("hosted-claim");
    let _daemon = home.start_daemon();
    let mut parent = home.connect();
    parent.hello_ext("sess-parent");
    spawn_fake(&home, &mut parent, "ch_0000000a");
    parent.request_ok(json!({"type": "agent_park", "child_id": "ch_0000000a"}));
    // The stand-in wrote nothing; a child's pi would have.
    let file = home.path.join("ch_0000000a.jsonl");
    fs::write(&file, "conversation").unwrap();

    let mut user = home.connect();
    user.hello(
        json!({"type": "hello", "client_kind": "extension", "session_id": "sess-user",
        "pi_pid": std::process::id(), "session_file": file}),
    );
    let held = |conn: &mut Conn| {
        conn.request_ok(json!({"type": "hosted_lookup", "session_id": "ch_0000000a"}))["hosted"]
            .clone()
    };
    let seen = held(&mut user);
    assert_eq!(seen["driver"], "external", "{seen}");
    assert_eq!(seen["parent_session"], "sess-user", "{seen}");
    let refused = parent.request(json!({"type": "agent_input", "child_id": "ch_0000000a",
        "op": "prompt", "text": "hi", "source": "parent"}));
    assert_eq!(refused["error"]["code"], "E_FORBIDDEN", "{refused}");
    let claims: Vec<std::path::PathBuf> =
        serde_json::from_slice(&fs::read(home.path.join("claimed-sessions.json")).unwrap())
            .unwrap();
    assert_eq!(claims, [file.canonicalize().unwrap()]);

    drop(user);
    let back = poll_until(Duration::from_secs(5), || {
        let seen = held(&mut parent);
        (seen["driver"] == "parent").then_some(seen)
    })
    .expect("the child goes back to its parent");
    assert_eq!(back["parent_session"], "sess-parent", "{back}");
}

#[test]
fn a_warm_agent_keeps_the_daemon_alive_after_its_parent_disconnects() {
    let home = Home::new("hosted-lifetime");
    let daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-life");
    let spawned = spawn_fake(&home, &mut conn, "ch_lifeline");
    assert_eq!(spawned["ok"], json!(true));
    drop(conn);
    // Past the 5s idle grace on the daemon's own clock: a real sleep never
    // moves the manual clock, so under test-clock it proved nothing.
    home.settle();
    home.advance_now(6_000);
    home.settle();
    let mut again = home.connect();
    let hello = again.hello_cli();
    assert_eq!(
        hello["ok"],
        json!(true),
        "daemon exited while a subagent was warm: {hello}"
    );
    drop(again);
    drop(daemon);
}

#[test]
fn warm_child_visibility_tracks_daemon_death_and_restart() {
    let home = Home::new("hosted-visibility");
    let mut daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-gone");
    spawn_fake(&home, &mut conn, "ch_visibility");
    let records = home.path.join("sessions/sess-gone/agents");
    fs::create_dir_all(&records).unwrap();
    fs::write(records.join("ch_visibility.json"), json!({
        "v":1,"kind":"agent","child_id":"ch_visibility","run_id":"run_hosted",
        "session_id":"sess-gone","name":"worker","agent":"worker","status":"running",
        "started_at": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
    }).to_string()).unwrap();
    drop(conn);
    let shown = || {
        let out = home.cli(
            &["show", "ch_visibility", "--json"],
            Duration::from_secs(10),
        );
        assert!(out.status.success(), "{}", out.stderr);
        serde_json::from_str::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(
        shown()["agent"]["status"],
        "running",
        "warm child outlives parent"
    );
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    assert_eq!(
        shown()["agent"]["status"],
        "interrupted",
        "dead daemon cannot own warm children"
    );
    let _restarted = home.start_daemon();
    let mut cli = home.connect();
    cli.hello_cli();
    let lookup = cli.request_ok(json!({"type":"hosted_lookup","session_id":"ch_visibility"}));
    assert_eq!(lookup["hosted"]["residency"], "parked");
    let disk: Value =
        serde_json::from_slice(&fs::read(home.path.join("agents/ch_visibility.json")).unwrap())
            .unwrap();
    assert_eq!(
        disk["residency"], "parked",
        "persist the restart reset for offline readers"
    );
    assert_eq!(disk["activity"], "idle");
    assert_eq!(
        shown()["agent"]["status"],
        "interrupted",
        "restart must not resurrect the old process"
    );
    let listed = home.cli(&["ls", "--all", "--json"], Duration::from_secs(10));
    assert!(listed.status.success(), "{}", listed.stderr);
    let rows: Vec<Value> = serde_json::from_str(&listed.stdout).unwrap();
    assert!(!rows
        .iter()
        .any(|row| row["id"] == "ch_visibility" && row["running"] == true));
}

/// A hosted child's foreground shell must not keep running after the
/// child process is gone.
#[test]
fn a_killed_hosted_child_stops_its_shell() {
    let home = Home::new("hosted-orphan-shell");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-orphan");
    let spawned = spawn_fake(&home, &mut conn, "ch_orphan01");
    let child_pid = spawned["pid"].as_u64().unwrap_or(0) as u32;
    assert!(child_pid > 0, "hosted child pid from spawn: {spawned}");
    let (task_id, _shell_pid) = conn.start_with(json!({
        "type": "start",
        "kind": "shell",
        "command": "sleep 300",
        "cwd": task_cwd(),
        "env": task_env(),
        "run_in_background": true,
        "origin": {"via": "child-bash", "child_id": "ch_orphan01", "run_id": "run_hosted"},
    }));
    assert_eq!(conn.task(&task_id).unwrap()["status"], "running");
    let _ = unsafe { libc::kill(child_pid as i32, libc::SIGKILL) };
    let stopped = poll_until(Duration::from_secs(5), || {
        let rec = conn.task(&task_id)?;
        (rec["status"] != "running").then_some(rec)
    });
    let rec = stopped.expect("the child's shell must stop after the hosted process dies");
    assert_ne!(rec["status"], "running", "{rec}");
}

const BUSY_PI: &str = r#"
import json, sys, os, threading
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
abort_file = os.environ.get("ABORT_FILE", "")
started_file = os.environ.get("STARTED_FILE", "")
stop = threading.Event()
def work():
    if started_file:
        open(started_file, "w").write("started")
    stop.wait(120)
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    rid = msg.get("id")
    kind = msg.get("type")
    def reply(data):
        emit({"type": "response", "id": rid, "command": kind, "success": True, "data": data})
    if kind == "get_state":
        reply({
            "sessionId": os.environ.get("PI_FAMULUS_CHILD_ID", "x"),
            "sessionFile": os.environ.get("FAKE_SESSION_FILE", "/tmp/fake-session.jsonl"),
            "isStreaming": not stop.is_set() and os.path.exists(started_file) if started_file else False,
            "messageCount": 0,
        })
    elif kind == "prompt":
        reply({"disposition": "started"})
        emit({"type": "agent_start"})
        threading.Thread(target=work, daemon=True).start()
    elif kind == "abort":
        if abort_file:
            open(abort_file, "w").write("aborted")
        stop.set()
        reply({})
        emit({"type": "agent_settled", "aborted": True})
    else:
        reply({})
"#;

fn spawn_busy(
    home: &Home,
    conn: &mut Conn,
    child_id: &str,
) -> (Value, std::path::PathBuf, std::path::PathBuf) {
    let script = home.path.join("busy-pi.py");
    if !script.exists() {
        fs::write(&script, BUSY_PI).unwrap();
    }
    let session = home.path.join(format!("{child_id}.jsonl"));
    let abort_file = home.path.join(format!("{child_id}.aborted"));
    let started_file = home.path.join(format!("{child_id}.started"));
    let mut env = task_env();
    env["FAKE_SESSION_FILE"] = json!(session);
    env["ABORT_FILE"] = json!(abort_file);
    env["STARTED_FILE"] = json!(started_file);
    let spawned = conn.request_ok(json!({
        "type": "agent_spawn",
        "child_id": child_id,
        "run_id": "run_hosted",
        "name": "worker",
        "argv": ["python3", script],
        "cwd": "/tmp",
        "env": env,
    }));
    conn.request_ok(json!({
        "type": "agent_input",
        "child_id": child_id,
        "op": "prompt",
        "text": "work",
        "source": "parent",
    }));
    let running = poll_until(Duration::from_secs(5), || {
        let found = conn.request(json!({"type": "hosted_lookup", "session_id": child_id}));
        (found["hosted"]["activity"] == "running").then_some(())
    });
    assert!(running.is_some(), "busy child never started: {spawned}");
    (spawned, abort_file, started_file)
}

#[test]
fn a_parent_reconnect_within_grace_does_not_abort_a_running_child() {
    let home = Home::new("hosted-grace-rebind");
    fs::write(
        home.path.join("config.json"),
        r#"{"hosted":{"parentDisconnectGraceMs":15000}}"#,
    )
    .unwrap();
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-grace");
    let (_spawned, abort_file, _) = spawn_busy(&home, &mut conn, "ch_grace01");
    drop(conn);
    let disconnected = poll_until(Duration::from_secs(5), || {
        let text = fs::read_to_string(home.path.join("sessions/sess-grace/events.jsonl")).ok()?;
        text.contains("session.disconnect").then_some(())
    });
    assert!(
        disconnected.is_some(),
        "parent disconnect was never recorded"
    );
    let mut again = home.connect();
    again.hello_ext("sess-grace");
    home.wait_timer("agent-retention", 250);
    home.advance_now(20_000);
    home.settle();
    assert!(
        !abort_file.exists(),
        "running child was aborted after a same-session reconnect"
    );
    let found = again.request_ok(json!({"type": "hosted_lookup", "session_id": "ch_grace01"}));
    assert_eq!(found["hosted"]["activity"], "running", "{found}");
}

#[test]
fn a_parent_that_does_not_reconnect_aborts_after_grace() {
    let home = Home::new("hosted-grace-expire");
    fs::write(
        home.path.join("config.json"),
        r#"{"hosted":{"parentDisconnectGraceMs":15000}}"#,
    )
    .unwrap();
    let _daemon = home.start_daemon();
    let mut supervisor = home.connect();
    supervisor.hello_cli();
    supervisor.request_ok(json!({"type": "supervise"}));
    let mut conn = home.connect();
    conn.hello_ext("sess-expire");
    let (_spawned, abort_file, _) = spawn_busy(&home, &mut conn, "ch_grace02");
    drop(conn);
    let disconnected = poll_until(Duration::from_secs(5), || {
        let text = fs::read_to_string(home.path.join("sessions/sess-expire/events.jsonl")).ok()?;
        text.contains("session.disconnect").then_some(())
    });
    assert!(
        disconnected.is_some(),
        "parent disconnect was never recorded"
    );
    home.wait_timer("agent-retention", 250);
    home.advance_now(15_000);
    home.settle();
    let aborted = poll_until(Duration::from_secs(5), || abort_file.exists().then_some(()));
    assert!(
        aborted.is_some(),
        "running child was not aborted after the disconnect grace elapsed"
    );
    drop(supervisor);
}

/// A fake pi whose progress the test gates with files named after the child.
/// Every process appends its pid, and whether the one before it was still
/// running, to `<id>.launches`.
///
/// `<id>.hold` keeps a turn open. `<id>.linger` keeps the process running
/// after its stdin closes, until `<id>.go-<n>` (n: the launch) appears; it
/// then ends its turn and exits. `<id>.refuse-state` and `<id>.refuse-prompt`
/// refuse those requests.
const GATED_PI: &str = r#"
import json, sys, os, time
gates = os.environ["GATE_DIR"]
child = os.environ["PI_FAMULUS_CHILD_ID"]
def path(name):
    return os.path.join(gates, child + "." + name)
def running(pid):
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False
try:
    launches = open(path("launches")).read().split("\n")
except OSError:
    launches = []
launches = [line for line in launches if line]
nth = len(launches) + 1
before = int(running(int(launches[-1].split()[0]))) if launches else 0
with open(path("launches"), "a") as f:
    f.write("%d %d\n" % (os.getpid(), before))
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def say(text):
    emit({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}})
for raw in sys.stdin:
    msg = json.loads(raw)
    rid, kind = msg.get("id"), msg.get("type")
    refused = os.path.exists(path("refuse-state" if kind == "get_state" else "refuse-prompt")) and kind in ("get_state", "prompt")
    data = {}
    if kind == "get_state":
        data = {"sessionFile": path("jsonl"), "isStreaming": False}
    emit({"type": "response", "id": rid, "command": kind, "success": not refused, "data": data})
    if kind == "prompt" and not refused:
        emit({"type": "agent_start"})
        if not os.path.exists(path("hold")):
            say("reply %d" % nth)
            emit({"type": "agent_settled", "aborted": False})
if os.path.exists(path("linger")) or os.path.exists(path("refuse-state")):
    deadline = time.time() + 60
    while not os.path.exists(path("go-%d" % nth)) and time.time() < deadline:
        time.sleep(0.02)
    say("late from %d" % nth)
    emit({"type": "agent_settled", "aborted": False})
"#;

fn gate(home: &Home, child_id: &str, name: &str) {
    fs::write(home.path.join(format!("{child_id}.{name}")), "").unwrap();
}

fn gated_spawn(home: &Home, child_id: &str) -> Value {
    let script = home.path.join("gated-pi.py");
    if !script.exists() {
        fs::write(&script, GATED_PI).unwrap();
    }
    let mut env = task_env();
    env["GATE_DIR"] = json!(home.path);
    json!({
        "type": "agent_spawn",
        "child_id": child_id,
        "run_id": "run_hosted",
        "name": "worker",
        "argv": ["python3", script],
        "cwd": "/tmp",
        "env": env,
    })
}

/// Send without waiting for the answer; `Conn::wait_id` takes it.
fn send_as(conn: &mut Conn, id: &str, mut request: Value) {
    request["v"] = json!(1);
    request["id"] = json!(id);
    conn.send(&request);
}

fn answer(conn: &mut Conn, id: &str) -> Value {
    let reply = conn
        .wait_id(id, Duration::from_secs(20))
        .unwrap_or_else(|| panic!("no answer to {id}"));
    assert_eq!(reply["ok"], json!(true), "{reply}");
    reply
}

/// The processes started for a child: pid, and whether the previous one was
/// still running then.
fn launches(home: &Home, child_id: &str) -> Vec<(u32, bool)> {
    fs::read_to_string(home.path.join(format!("{child_id}.launches")))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let mut parts = line.split(' ');
            let pid = parts.next().unwrap().parse().unwrap();
            (pid, parts.next() == Some("1"))
        })
        .collect()
}

fn input(conn: &mut Conn, child_id: &str, op: &str, source: &str) -> Value {
    conn.request(json!({
        "type": "agent_input",
        "child_id": child_id,
        "op": op,
        "text": "go",
        "source": source,
    }))
}

fn looked_up(conn: &mut Conn, child_id: &str) -> Value {
    conn.request_ok(json!({"type": "hosted_lookup", "session_id": child_id}))["hosted"].clone()
}

/// A child whose process is parked and does not exit until it is told to.
fn parked_lingering(home: &Home, conn: &mut Conn, child_id: &str) {
    gate(home, child_id, "linger");
    conn.request_ok(gated_spawn(home, child_id));
    conn.request_ok(json!({"type": "agent_park", "child_id": child_id}));
}

#[test]
fn a_start_waits_for_the_previous_process_to_exit() {
    let home = Home::new("hosted-one-wait");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-one");
    parked_lingering(&home, &mut conn, "ch_0000000a");

    send_as(&mut conn, "again", gated_spawn(&home, "ch_0000000a"));
    // Long enough for a start that does not wait to have run.
    std::thread::sleep(Duration::from_secs(1));
    gate(&home, "ch_0000000a", "go-1");
    let started = answer(&mut conn, "again");

    assert_eq!(started["residency"], "warm", "{started}");
    let launched = launches(&home, "ch_0000000a");
    assert_eq!(launched.len(), 2, "{launched:?}");
    assert!(!launched[1].1, "two processes of one child at once");
}

#[test]
fn a_process_that_does_not_exit_is_ended_before_the_next() {
    let home = Home::new("hosted-one-end");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-one");
    parked_lingering(&home, &mut conn, "ch_0000000b");

    send_as(&mut conn, "again", gated_spawn(&home, "ch_0000000b"));
    let started = answer(&mut conn, "again");

    assert_eq!(started["residency"], "warm", "{started}");
    let launched = launches(&home, "ch_0000000b");
    assert_eq!(launched.len(), 2, "{launched:?}");
    assert!(!launched[1].1, "two processes of one child at once");
    assert!(
        !pid_running(launched[0].0),
        "the old process is still running"
    );
}

#[test]
fn two_starts_of_one_child_make_one_process() {
    let home = Home::new("hosted-one-twice");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-one");
    parked_lingering(&home, &mut conn, "ch_0000000c");

    send_as(&mut conn, "first", gated_spawn(&home, "ch_0000000c"));
    send_as(&mut conn, "second", gated_spawn(&home, "ch_0000000c"));
    std::thread::sleep(Duration::from_secs(1));
    gate(&home, "ch_0000000c", "go-1");
    answer(&mut conn, "first");
    answer(&mut conn, "second");

    // The launch is written by the fake itself, a moment after the answer of
    // a start that found the child already starting.
    let prompted = input(&mut conn, "ch_0000000c", "prompt", "parent");
    assert_eq!(prompted["ok"], json!(true), "{prompted}");
    let launched = launches(&home, "ch_0000000c");
    assert_eq!(launched.len(), 2, "{launched:?}");
    assert!(!launched[1].1, "two processes of one child at once");
}

#[test]
fn what_a_replaced_process_left_does_not_reach_the_new_one() {
    let home = Home::new("hosted-one-leftover");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-one");
    parked_lingering(&home, &mut conn, "ch_0000000d");

    send_as(&mut conn, "again", gated_spawn(&home, "ch_0000000d"));
    gate(&home, "ch_0000000d", "go-1");
    answer(&mut conn, "again");
    let prompted = input(&mut conn, "ch_0000000d", "prompt", "parent");

    assert_eq!(prompted["ok"], json!(true), "stdin closed: {prompted}");
    let settled = poll_until(Duration::from_secs(5), || {
        let child = looked_up(&mut conn, "ch_0000000d");
        (child["last_text"] == "reply 2").then_some(child)
    })
    .expect("the new process's reply");
    assert_eq!(settled["residency"], "warm", "{settled}");
}

/// Ends a turn as pi 1.0.0 does: how it ended is the stop reason of the last
/// assistant message, and `agent_settled` is bare. The prompt's text is that
/// stop reason; `silent` is a turn with no assistant message.
const STOPPING_PI: &str = r#"
import json, sys
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for raw in sys.stdin:
    msg = json.loads(raw)
    rid, kind, text = msg.get("id"), msg.get("type"), msg.get("message")
    data = {"disposition": "started"} if kind == "prompt" else {"isStreaming": False}
    emit({"type": "response", "id": rid, "command": kind, "success": True, "data": data})
    if kind == "prompt":
        emit({"type": "agent_start"})
        if text != "silent":
            emit({"type": "message_end", "message": {"role": "assistant", "content": [], "stopReason": text}})
        emit({"type": "agent_end", "messages": [], "willRetry": False})
        emit({"type": "agent_settled"})
"#;

#[test]
fn a_turn_is_recorded_as_its_last_assistant_message_ended() {
    let home = Home::new("hosted-stop");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-stop");
    fs::write(home.path.join("fake-pi.py"), STOPPING_PI).unwrap();
    let turn = |conn: &mut Conn, child: &str, reason: &str, expected: &str| {
        conn.request_ok(
            json!({"type": "agent_input", "child_id": child, "op": "prompt",
            "text": reason, "source": "parent"}),
        );
        let settled = poll_until(Duration::from_secs(10), || {
            (looked_up(conn, child)["last_settle"] == expected).then_some(())
        });
        assert!(
            settled.is_some(),
            "{reason}: {} instead of {expected}",
            looked_up(conn, child)
        );
    };
    for (child, reason, expected) in [
        ("ch_000000a1", "stop", "completed"),
        ("ch_000000a2", "error", "failed"),
        ("ch_000000a3", "aborted", "aborted"),
        ("ch_000000a4", "silent", "unknown"),
    ] {
        spawn_fake(&home, &mut conn, child);
        turn(&mut conn, child, reason, expected);
    }
    // One turn's ending is not taken for the next one's.
    turn(&mut conn, "ch_000000a1", "silent", "unknown");
}

#[test]
fn a_parked_turn_with_no_replacement_still_reports() {
    let home = Home::new("hosted-one-report");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-one");
    let id = "ch_0000000e";
    gate(&home, id, "hold");
    gate(&home, id, "linger");
    conn.request_ok(gated_spawn(&home, id));
    input(&mut conn, id, "prompt", "parent");
    conn.request_ok(json!({"type": "agent_park", "child_id": id}));
    gate(&home, id, "go-1");

    let child = poll_until(Duration::from_secs(5), || {
        let child = looked_up(&mut conn, id);
        (child["last_settle"] == "completed").then_some(child)
    })
    .expect("the parked turn's result");
    assert_eq!(child["last_text"], "late from 1", "{child}");
    assert_eq!(child["residency"], "parked", "{child}");
    // The event can follow the answer to the look that saw the result.
    let told = conn.wait_event(Duration::from_secs(10), |e| {
        e.to_string().contains("late from 1")
    });
    assert!(told.is_some(), "the parent was not told");
}

#[test]
fn a_start_that_fails_ends_its_own_process_and_no_other() {
    let home = Home::new("hosted-one-failed");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-one");
    conn.request_ok(gated_spawn(&home, "ch_0000000f"));
    // Refuses the first state request, then ignores its closed stdin.
    gate(&home, "ch_00000010", "refuse-state");

    let refused = conn.request(gated_spawn(&home, "ch_00000010"));

    assert_eq!(refused["ok"], json!(false), "{refused}");
    let failed = launches(&home, "ch_00000010")[0].0;
    assert!(
        poll_true(Duration::from_secs(5), || !pid_running(failed)),
        "the process of the failed start is still running"
    );
    let child = looked_up(&mut conn, "ch_00000010");
    assert_eq!(child["activity"], "failed", "{child}");
    assert_eq!(child["residency"], "none", "{child}");
    assert!(pid_running(launches(&home, "ch_0000000f")[0].0));
}

#[test]
fn a_parked_child_still_in_its_turn_keeps_the_daemon() {
    let home = Home::new("hosted-one-winding");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-winding");
    let id = "ch_00000011";
    gate(&home, id, "hold");
    gate(&home, id, "linger");
    conn.request_ok(gated_spawn(&home, id));
    input(&mut conn, id, "prompt", "parent");
    conn.request_ok(json!({"type": "agent_park", "child_id": id}));
    drop(conn);
    let gone = poll_until(Duration::from_secs(5), || {
        let log = fs::read_to_string(home.path.join("sessions/sess-winding/events.jsonl")).ok()?;
        log.contains("session.disconnect").then_some(())
    });
    assert!(gone.is_some(), "parent disconnect was never recorded");
    // Past the 5s idle grace on the daemon's own clock.
    for _ in 0..3 {
        home.settle();
        home.advance_now(6_000);
    }
    home.settle();
    let mut again = home.connect();
    let hello = again.hello_cli();
    assert_eq!(
        hello["ok"],
        json!(true),
        "daemon exited under a turn: {hello}"
    );
    gate(&home, id, "go-1");
}

#[test]
fn a_look_or_a_refused_prompt_attaches_no_user() {
    let home = Home::new("hosted-one-look");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-look");
    let id = "ch_00000012";
    conn.request_ok(gated_spawn(&home, id));
    for op in [
        "get_entries",
        "get_state",
        "get_session_stats",
        "abort",
        "clear_queue",
    ] {
        let reply = input(&mut conn, id, op, "user");
        assert_eq!(reply["driver"], "parent", "{op}: {reply}");
        assert_eq!(looked_up(&mut conn, id)["driver"], "parent", "{op}");
    }
    gate(&home, id, "refuse-prompt");
    let refused = input(&mut conn, id, "prompt", "user");
    assert_eq!(refused["ok"], json!(false), "{refused}");
    assert_eq!(looked_up(&mut conn, id)["driver"], "parent");

    fs::remove_file(home.path.join(format!("{id}.refuse-prompt"))).unwrap();
    let taken = input(&mut conn, id, "prompt", "user");
    assert_eq!(taken["driver"], "user", "{taken}");
    assert_eq!(looked_up(&mut conn, id)["driver"], "user");
}

/// The children `status` holds as alive.
fn alive_children(conn: &mut Conn) -> Value {
    conn.request_ok(json!({"type": "status", "include_sessions": false}))["warm_agents"].clone()
}

#[test]
fn a_parked_process_that_does_not_exit_is_ended_after_30s() {
    let home = Home::new("hosted-one-stuck");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-stuck");
    let id = "ch_00000013";
    parked_lingering(&home, &mut conn, id);
    let pid = launches(&home, id)[0].0;
    // Two ticks of the daemon's own clock: the park is seen by then.
    home.advance("agent-retention", 250);
    home.advance("agent-retention", 250);
    home.advance("agent-retention", 250);
    home.advance_now(29_000);
    home.settle();
    assert!(pid_running(pid), "ended before its 30 seconds");
    assert_eq!(alive_children(&mut conn), json!([id]));

    home.advance_now(1_000);
    home.settle();

    assert!(
        poll_true(Duration::from_secs(5), || !pid_running(pid)),
        "the parked process is still there"
    );
    let gone = poll_true(Duration::from_secs(5), || {
        alive_children(&mut conn) == json!([])
    });
    assert!(gone, "still counted as alive");
}

/// Start `child` as the fake pi would be, for `run`, with `flags`.
fn spawn_of_run(home: &Home, conn: &mut Conn, child: &str, run: &str, flags: &[&str]) -> Value {
    let script = home.path.join("fake-pi.py");
    fs::write(&script, FAKE_PI).unwrap();
    let mut env = task_env();
    env["FAKE_SESSION_FILE"] = json!(home.path.join(format!("{child}.jsonl")));
    let mut argv = vec!["python3".to_string(), script.display().to_string()];
    argv.extend(flags.iter().map(|f| f.to_string()));
    conn.request(
        json!({"type": "agent_spawn", "child_id": child, "run_id": run,
        "name": "worker", "argv": argv, "cwd": "/tmp", "env": env}),
    )
}

#[test]
fn a_child_of_one_run_is_not_started_for_another() {
    let home = Home::new("hosted-other-run");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-run");
    let child = "ch_0b000001";
    spawn_fake(&home, &mut conn, child);

    for parked in [false, true] {
        if parked {
            conn.request_ok(json!({"type": "agent_park", "child_id": child}));
        }
        let refused = spawn_of_run(&home, &mut conn, child, "run_other", &[]);
        assert_eq!(refused["error"]["code"], "E_FORBIDDEN", "{refused}");
    }
    let seen = looked_up(&mut conn, child);
    assert_eq!(seen["residency"], "parked", "{seen}");
}

/// A pi of a user's that has a file open, taking no child: not an extension.
fn open_in_a_users_pi(home: &Home, file: &std::path::Path) -> Conn {
    let mut pi = home.connect();
    pi.hello(
        json!({"type": "hello", "client_kind": "cli", "session_id": "sess-user-cli",
        "pi_pid": std::process::id(), "session_file": file}),
    );
    pi
}

#[test]
fn a_file_open_in_a_users_pi_is_not_given_a_second_writer() {
    let home = Home::new("hosted-open-file");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-open");
    // Not written yet: pi names its file before it writes it.
    let named = home.path.join("named.jsonl");
    let child = "ch_0b000002";
    let _named = open_in_a_users_pi(&home, &named);
    let resume = ["--mode", "rpc", "--session", named.to_str().unwrap()];
    let refused = spawn_of_run(&home, &mut conn, child, "r", &resume);
    assert_eq!(refused["error"]["code"], "E_FORBIDDEN", "{refused}");
    assert_eq!(looked_up(&mut conn, child), Value::Null);

    // The archived file of the child, which pi opens by its id.
    let child = "ch_0b000003";
    let archive = home.path.join("agents/sessions");
    fs::create_dir_all(&archive).unwrap();
    let archived = archive.join(format!("2026-01-01_{child}.jsonl"));
    fs::write(&archived, "the conversation").unwrap();
    let _archived = open_in_a_users_pi(&home, &archived);
    let by_id = ["--mode", "rpc", "--session-id", child];
    let refused = spawn_of_run(&home, &mut conn, child, "r", &by_id);
    assert_eq!(refused["error"]["code"], "E_FORBIDDEN", "{refused}");
}

// --- what a request assumes of the child's conversation ---

/// A fake pi that keeps its conversation as pi does and logs what it is given:
/// its arguments per launch to `<id>.argv`, every prompt to `<id>.got`.
///
/// The prompt `refuse` is refused, `accept` taken with no turn, and `hold` is
/// answered once `<id>.go` exists. With `<id>.linger` it does not exit on its
/// closed stdin until `<id>.go` exists.
const TALKING_PI: &str = r#"
import json, sys, os, glob, time
args = sys.argv[1:]
gates = os.environ["GATE_DIR"]
child = os.environ["PI_FAMULUS_CHILD_ID"]
def path(name):
    return os.path.join(gates, child + "." + name)
def flag(name):
    return args[args.index(name) + 1] if name in args else None
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def wait_go():
    deadline = time.time() + 60
    while not os.path.exists(path("go")) and time.time() < deadline:
        time.sleep(0.02)
with open(path("argv"), "a") as f:
    f.write(json.dumps(args) + "\n")
session = flag("--session")
if session is None:
    where = flag("--session-dir") or os.path.join(gates, "own")
    os.makedirs(where, exist_ok=True)
    found = glob.glob(os.path.join(where, "*_" + child + ".jsonl"))
    session = found[0] if found else os.path.join(where, "2026_" + child + ".jsonl")
for raw in sys.stdin:
    msg = json.loads(raw)
    rid, kind, text = msg.get("id"), msg.get("type"), msg.get("message")
    data = {}
    if kind == "get_state":
        data = {"sessionFile": session, "sessionId": child, "isStreaming": False}
    elif kind == "prompt":
        with open(path("got"), "a") as f:
            f.write(text + "\n")
        if text == "hold":
            wait_go()
    ok = text != "refuse"
    emit({"type": "response", "id": rid, "command": kind, "success": ok, "data": data})
    if kind == "prompt" and ok and text != "accept":
        emit({"type": "agent_start"})
        with open(session, "a") as f:
            f.write(json.dumps(text) + "\n")
        emit({"type": "agent_settled", "aborted": False})
if os.path.exists(path("linger")):
    wait_go()
"#;

const SAID: [Option<&str>; 3] = [Some("required"), Some("fresh"), None];

/// The arguments the extension starts a new child with.
fn new_child(id: &str) -> [&str; 4] {
    ["--mode", "rpc", "--session-id", id]
}

fn spawn_request(
    home: &Home,
    child: &str,
    flags: &[&str],
    session_file: Option<&std::path::Path>,
    conversation: Option<&str>,
) -> Value {
    let script = home.path.join("talking-pi.py");
    fs::write(&script, TALKING_PI).unwrap();
    let mut env = task_env();
    env["GATE_DIR"] = json!(home.path);
    let mut argv = vec!["python3".to_string(), script.display().to_string()];
    argv.extend(flags.iter().map(|f| f.to_string()));
    let mut request = json!({"type": "agent_spawn", "child_id": child, "run_id": "r",
        "name": "worker", "argv": argv, "cwd": "/tmp", "env": env});
    if let Some(file) = session_file {
        request["session_file"] = json!(file);
    }
    if let Some(conversation) = conversation {
        request["conversation"] = json!(conversation);
    }
    request
}

fn start(
    home: &Home,
    conn: &mut Conn,
    child: &str,
    flags: &[&str],
    conversation: Option<&str>,
) -> Value {
    conn.request(spawn_request(home, child, flags, None, conversation))
}

/// An `agent_spawn` resuming `file` as the extension asks for it.
fn resume(
    home: &Home,
    conn: &mut Conn,
    child: &str,
    file: &std::path::Path,
    conversation: Option<&str>,
) -> Value {
    let flags = ["--mode", "rpc", "--session", file.to_str().unwrap()];
    conn.request(spawn_request(home, child, &flags, Some(file), conversation))
}

fn input_request(child: &str, op: &str, text: &str, conversation: Option<&str>) -> Value {
    let mut request = json!({"type": "agent_input", "child_id": child, "op": op,
        "text": text, "source": "parent"});
    if let Some(conversation) = conversation {
        request["conversation"] = json!(conversation);
    }
    request
}

fn say(conn: &mut Conn, child: &str, text: &str, conversation: Option<&str>) -> Value {
    conn.request(input_request(child, "prompt", text, conversation))
}

fn code(reply: &Value) -> &str {
    reply["error"]["code"].as_str().unwrap_or("accepted")
}

fn lines(home: &Home, name: String) -> Vec<String> {
    fs::read_to_string(home.path.join(name))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// The arguments of each pi started for `child`.
fn started(home: &Home, child: &str) -> Vec<Vec<String>> {
    lines(home, format!("{child}.argv"))
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// The prompts the pis of `child` were given.
fn got(home: &Home, child: &str) -> Vec<String> {
    lines(home, format!("{child}.got"))
}

fn archive_of(home: &Home) -> std::path::PathBuf {
    home.path.join("agents/sessions")
}

/// Where a new conversation of `child` is written.
fn archived_file(home: &Home, child: &str) -> std::path::PathBuf {
    archive_of(home).join(format!("2026_{child}.jsonl"))
}

fn fresh_args(home: &Home, child: &str) -> Vec<String> {
    let archive = archive_of(home).display().to_string();
    [
        "--mode",
        "rpc",
        "--session-dir",
        &archive,
        "--session-id",
        child,
    ]
    .map(String::from)
    .to_vec()
}

fn resume_args(file: &std::path::Path) -> Vec<String> {
    ["--mode", "rpc", "--session", file.to_str().unwrap()]
        .map(String::from)
        .to_vec()
}

/// The control record but for what the exit of a parked process stamps.
fn record(home: &Home, child: &str) -> Value {
    let path = home.path.join(format!("agents/{child}.json"));
    let Ok(bytes) = fs::read(path) else {
        return Value::Null;
    };
    let mut record: Value = serde_json::from_slice(&bytes).unwrap();
    record.as_object_mut().unwrap().remove("idle_since");
    record
}

/// Park, and wait for the process to have gone.
fn park(conn: &mut Conn, child: &str) {
    conn.request_ok(json!({"type": "agent_park", "child_id": child}));
    poll_until(Duration::from_secs(10), || {
        let alive = alive_children(conn);
        let alive = alive.as_array().expect("warm_agents");
        (!alive.iter().any(|id| id == child)).then_some(())
    })
    .expect("the process exits");
}

/// A daemon, and a parent connected to it.
fn talking(name: &str) -> (Home, DaemonChild, Conn) {
    let home = Home::new(name);
    let daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-talk");
    (home, daemon, conn)
}

/// A parked child with a conversation, and its file.
fn parked_with_conversation(home: &Home, conn: &mut Conn, child: &str) -> std::path::PathBuf {
    let reply = start(home, conn, child, &new_child(child), Some("fresh"));
    assert_eq!(code(&reply), "accepted", "{reply}");
    let reply = say(conn, child, "task", Some("fresh"));
    assert_eq!(code(&reply), "accepted", "{reply}");
    let file = archived_file(home, child);
    poll_until(Duration::from_secs(10), || file.exists().then_some(())).expect("written");
    park(conn, child);
    file
}

#[test]
fn a_spawn_of_a_child_that_is_not_running_is_as_its_conversation_allows() {
    let (home, _daemon, mut conn) = talking("conv-spawn-stopped");

    // Nothing to go on from: nothing is started and nothing recorded.
    let id = "ch_0c000001";
    let reply = start(&home, &mut conn, id, &new_child(id), Some("required"));
    assert_eq!(code(&reply), "E_NO_SESSION", "{reply}");
    assert!(started(&home, id).is_empty());
    assert_eq!(looked_up(&mut conn, id), Value::Null);

    // An empty file is no conversation: the task goes to a new one, and what
    // was named is not passed on.
    let id = "ch_0c000002";
    let empty = home.path.join("empty.jsonl");
    fs::write(&empty, "").unwrap();
    let reply = resume(&home, &mut conn, id, &empty, Some("required"));
    assert_eq!(code(&reply), "E_NO_SESSION", "{reply}");
    let reply = resume(&home, &mut conn, id, &empty, Some("fresh"));
    assert_eq!(code(&reply), "accepted", "{reply}");
    assert_eq!(started(&home, id), [fresh_args(&home, id)]);

    // A file with content is opened by `required` and refused to `fresh`.
    let id = "ch_0c000003";
    let file = home.path.join("talk.jsonl");
    fs::write(&file, "conversation\n").unwrap();
    let reply = resume(&home, &mut conn, id, &file, Some("fresh"));
    assert_eq!(code(&reply), "E_SESSION_EXISTS", "{reply}");
    assert!(started(&home, id).is_empty());
    // Named by `session_file` alone, and by a command naming nothing.
    let by_field = spawn_request(&home, id, &new_child(id), Some(&file), Some("required"));
    let reply = conn.request(by_field);
    assert_eq!(code(&reply), "accepted", "{reply}");
    assert_eq!(started(&home, id), [resume_args(&file)]);

    // The archive has a conversation under the child's id, named by nobody.
    let id = "ch_0c000004";
    fs::create_dir_all(archive_of(&home)).unwrap();
    fs::write(archived_file(&home, id), "conversation\n").unwrap();
    let reply = start(&home, &mut conn, id, &new_child(id), Some("fresh"));
    assert_eq!(code(&reply), "E_SESSION_EXISTS", "{reply}");
    assert!(started(&home, id).is_empty());
}

#[test]
fn a_spawn_of_a_running_child_is_answered_as_its_conversation_allows() {
    let (home, _daemon, mut conn) = talking("conv-spawn-running");
    let id = "ch_0c000005";
    start(&home, &mut conn, id, &new_child(id), Some("fresh"));

    // Its process has been given nothing.
    let reply = start(&home, &mut conn, id, &new_child(id), Some("required"));
    assert_eq!(code(&reply), "E_NO_SESSION", "{reply}");
    let reply = start(&home, &mut conn, id, &new_child(id), Some("fresh"));
    assert_eq!(code(&reply), "accepted", "{reply}");

    say(&mut conn, id, "task", Some("fresh"));
    let reply = start(&home, &mut conn, id, &new_child(id), Some("fresh"));
    assert_eq!(code(&reply), "E_SESSION_EXISTS", "{reply}");
    // No file is named, and none is needed.
    let reply = start(&home, &mut conn, id, &["--mode", "rpc"], Some("required"));
    assert_eq!(code(&reply), "accepted", "{reply}");
    assert_eq!(reply["residency"], "warm", "{reply}");
    let reply = start(&home, &mut conn, id, &new_child(id), None);
    assert_eq!(code(&reply), "accepted", "{reply}");

    let mut other = home.connect();
    other.hello_ext("sess-other");
    for conversation in SAID {
        let reply = start(&home, &mut other, id, &new_child(id), conversation);
        assert_eq!(code(&reply), "E_FORBIDDEN", "{reply}");
    }
    assert_eq!(started(&home, id).len(), 1);
}

#[test]
fn an_input_reaches_a_running_child_only_if_its_conversation_is_as_assumed() {
    let (home, _daemon, mut conn) = talking("conv-input-running");
    let id = "ch_0c000006";
    start(&home, &mut conn, id, &new_child(id), Some("fresh"));
    let before = record(&home, id);

    let reply = say(&mut conn, id, "steer", Some("required"));
    assert_eq!(code(&reply), "E_NO_SESSION", "{reply}");
    assert_eq!(record(&home, id), before);
    assert!(got(&home, id).is_empty(), "delivered");

    let reply = say(&mut conn, id, "task", Some("fresh"));
    assert_eq!(code(&reply), "accepted", "{reply}");
    let reply = say(&mut conn, id, "task again", Some("fresh"));
    assert_eq!(code(&reply), "E_SESSION_EXISTS", "{reply}");
    let reply = say(&mut conn, id, "more", Some("required"));
    assert_eq!(code(&reply), "accepted", "{reply}");
    let reply = say(&mut conn, id, "old", None);
    assert_eq!(code(&reply), "accepted", "{reply}");
    assert_eq!(got(&home, id), ["task", "more", "old"]);
}

#[test]
fn an_input_starts_a_parked_child_as_its_conversation_allows() {
    let (home, _daemon, mut conn) = talking("conv-input-parked");
    let id = "ch_0c000007";
    let file = parked_with_conversation(&home, &mut conn, id);
    let before = record(&home, id);

    let reply = say(&mut conn, id, "task", Some("fresh"));
    assert_eq!(code(&reply), "E_SESSION_EXISTS", "{reply}");
    assert_eq!(record(&home, id), before);
    assert_eq!(started(&home, id).len(), 1);

    let reply = say(&mut conn, id, "more", Some("required"));
    assert_eq!(code(&reply), "accepted", "{reply}");
    assert_eq!(started(&home, id)[1], resume_args(&file));

    // One that never had a conversation.
    let id = "ch_0c000008";
    start(&home, &mut conn, id, &new_child(id), Some("fresh"));
    park(&mut conn, id);
    let before = record(&home, id);
    let reply = say(&mut conn, id, "steer", Some("required"));
    assert_eq!(code(&reply), "E_NO_SESSION", "{reply}");
    assert_eq!(record(&home, id), before);
    assert_eq!(started(&home, id).len(), 1);
    let reply = say(&mut conn, id, "task", Some("fresh"));
    assert_eq!(code(&reply), "accepted", "{reply}");
    assert_eq!(started(&home, id)[1], fresh_args(&home, id));
}

#[test]
fn nothing_follows_a_first_input_pi_has_not_answered() {
    let (home, _daemon, mut conn) = talking("conv-unanswered");
    let id = "ch_0c000009";
    start(&home, &mut conn, id, &new_child(id), Some("fresh"));
    send_as(
        &mut conn,
        "first",
        input_request(id, "prompt", "hold", Some("fresh")),
    );
    poll_until(Duration::from_secs(10), || {
        (got(&home, id) == ["hold"]).then_some(())
    })
    .expect("sent");

    let reply = say(&mut conn, id, "steer", Some("required"));
    assert_eq!(code(&reply), "E_NO_SESSION", "{reply}");
    let reply = say(&mut conn, id, "task", Some("fresh"));
    assert_eq!(code(&reply), "E_SESSION_EXISTS", "{reply}");

    gate(&home, id, "go");
    answer(&mut conn, "first");
    let reply = say(&mut conn, id, "more", Some("required"));
    assert_eq!(code(&reply), "accepted", "{reply}");
    assert_eq!(got(&home, id), ["hold", "more"]);
}

#[test]
fn a_refused_input_leaves_the_process_as_it_was_and_an_accepted_one_does_not() {
    let (home, _daemon, mut conn) = talking("conv-refused");
    let id = "ch_0c00000a";
    start(&home, &mut conn, id, &new_child(id), Some("fresh"));

    let reply = say(&mut conn, id, "refuse", Some("fresh"));
    assert_eq!(code(&reply), "E_BAD_REQUEST", "{reply}");
    let reply = say(&mut conn, id, "steer", Some("required"));
    assert_eq!(code(&reply), "E_NO_SESSION", "{reply}");
    // Taken, with no turn.
    let reply = say(&mut conn, id, "accept", Some("fresh"));
    assert_eq!(code(&reply), "accepted", "{reply}");
    let reply = say(&mut conn, id, "task", Some("fresh"));
    assert_eq!(code(&reply), "E_SESSION_EXISTS", "{reply}");
    let reply = say(&mut conn, id, "more", Some("required"));
    assert_eq!(code(&reply), "accepted", "{reply}");
}

#[test]
fn only_what_adds_to_the_conversation_is_held_to_the_field() {
    let (home, _daemon, mut conn) = talking("conv-ops");
    let id = "ch_0c00000b";
    start(&home, &mut conn, id, &new_child(id), Some("fresh"));
    let adds = ["prompt", "prompt_steer", "prompt_follow", "something_new"];
    let looks = [
        "abort",
        "clear_queue",
        "get_state",
        "get_entries",
        "get_last_assistant_text",
        "get_session_stats",
        "set_steering_mode",
    ];
    let ask = |conn: &mut Conn, op: &str, conversation: &str| {
        conn.request(input_request(id, op, "x", Some(conversation)))
    };

    for op in adds {
        let reply = ask(&mut conn, op, "required");
        assert_eq!(code(&reply), "E_NO_SESSION", "{op}: {reply}");
    }
    for op in looks {
        for conversation in ["required", "fresh"] {
            let reply = ask(&mut conn, op, conversation);
            assert_eq!(code(&reply), "accepted", "{op} {conversation}: {reply}");
        }
    }
    say(&mut conn, id, "task", Some("fresh"));
    for op in adds {
        let reply = ask(&mut conn, op, "fresh");
        assert_eq!(code(&reply), "E_SESSION_EXISTS", "{op}: {reply}");
    }
}

#[test]
fn what_cannot_be_looked_at_proves_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let (home, _daemon, mut conn) = talking("conv-unknown-file");
    let id = "ch_0c00000c";
    let file = parked_with_conversation(&home, &mut conn, id);
    let refused = |conn: &mut Conn| {
        let before = record(&home, id);
        for (conversation, wanted) in [("required", "E_NO_SESSION"), ("fresh", "E_SESSION_EXISTS")]
        {
            let reply = resume(&home, conn, id, &file, Some(conversation));
            assert_eq!(code(&reply), wanted, "{reply}");
            assert!(reply.to_string().contains("cannot tell"), "{reply}");
            let reply = say(conn, id, "task", Some(conversation));
            assert_eq!(code(&reply), wanted, "{reply}");
        }
        assert_eq!(record(&home, id), before);
        assert_eq!(started(&home, id).len(), 1);
    };

    // Not a regular file.
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    refused(&mut conn);

    // SAFETY: reads the caller's id.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    // Not to be looked at: the same names, in a directory that is closed.
    fs::remove_dir(&file).unwrap();
    let closed = home.path.join("closed");
    fs::create_dir(&closed).unwrap();
    std::os::unix::fs::symlink(closed.join("a.jsonl"), &file).unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o0)).unwrap();
    refused(&mut conn);
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_file_open_in_a_users_pi_is_refused_before_anything_changes() {
    let (home, _daemon, mut conn) = talking("conv-open");
    // A parked child that never replied: its recorded file holds nothing and
    // would be dropped by a fresh start.
    let id = "ch_0c00000d";
    start(&home, &mut conn, id, &new_child(id), Some("fresh"));
    park(&mut conn, id);
    let file = archived_file(&home, id);
    let _users = open_in_a_users_pi(&home, &file);
    let before = record(&home, id);
    assert_eq!(before["session_file"], json!(file));

    for conversation in SAID {
        let reply = resume(&home, &mut conn, id, &file, conversation);
        assert_eq!(code(&reply), "E_FORBIDDEN", "{reply}");
        let reply = start(&home, &mut conn, id, &new_child(id), conversation);
        assert_eq!(code(&reply), "E_FORBIDDEN", "{reply}");
        let reply = say(&mut conn, id, "task", conversation);
        assert_eq!(code(&reply), "E_FORBIDDEN", "{reply}");
    }
    // Named by `session_file` alone.
    let other = home.path.join("other.jsonl");
    let _also = open_in_a_users_pi(&home, &other);
    let new = "ch_0c00000e";
    let request = spawn_request(&home, new, &new_child(new), Some(&other), Some("fresh"));
    let reply = conn.request(request);
    assert_eq!(code(&reply), "E_FORBIDDEN", "{reply}");

    assert_eq!(record(&home, id), before);
    assert_eq!(started(&home, id).len(), 1);
    assert!(started(&home, new).is_empty());
}

#[test]
fn two_different_conversations_are_not_chosen_between() {
    let (home, _daemon, mut conn) = talking("conv-two");
    let one = home.path.join("one.jsonl");
    let two = home.path.join("two.jsonl");
    fs::write(&one, "one\n").unwrap();
    fs::write(&two, "two\n").unwrap();

    // `session_file` against `--session`.
    let id = "ch_0c00000f";
    let flags = ["--mode", "rpc", "--session", two.to_str().unwrap()];
    for conversation in ["required", "fresh"] {
        let request = spawn_request(&home, id, &flags, Some(&one), Some(conversation));
        let reply = conn.request(request);
        assert_eq!(code(&reply), "E_BAD_REQUEST", "{reply}");
    }
    assert!(started(&home, id).is_empty());

    // The record against the request.
    let id = "ch_0c000010";
    let recorded = parked_with_conversation(&home, &mut conn, id);
    let before = record(&home, id);
    let reply = resume(&home, &mut conn, id, &one, Some("required"));
    assert_eq!(code(&reply), "E_BAD_REQUEST", "{reply}");
    assert_eq!(record(&home, id), before);
    assert_eq!(started(&home, id).len(), 1);

    // A name that holds nothing is no second conversation.
    let nowhere = home.path.join("nowhere.jsonl");
    let reply = resume(&home, &mut conn, id, &nowhere, Some("required"));
    assert_eq!(code(&reply), "accepted", "{reply}");
    assert_eq!(started(&home, id)[1], resume_args(&recorded));

    // Where a file was and where migration put it are one conversation.
    park(&mut conn, id);
    let was = home.path.join(recorded.file_name().unwrap());
    let reply = resume(&home, &mut conn, id, &was, Some("required"));
    assert_eq!(code(&reply), "accepted", "{reply}");
    assert_eq!(started(&home, id)[2], resume_args(&recorded));
}

/// What is chosen is chosen again after the wait for the previous process.
#[test]
fn a_conversation_found_after_the_wait_refuses_a_fresh_start() {
    let (home, _daemon, mut conn) = talking("conv-wait");
    let id = "ch_0c000011";
    gate(&home, id, "linger");
    start(&home, &mut conn, id, &new_child(id), Some("fresh"));
    conn.request_ok(json!({"type": "agent_park", "child_id": id}));

    send_as(
        &mut conn,
        "again",
        spawn_request(&home, id, &new_child(id), None, Some("fresh")),
    );
    std::thread::sleep(Duration::from_secs(1));
    fs::create_dir_all(archive_of(&home)).unwrap();
    fs::write(archived_file(&home, id), "written while it went\n").unwrap();
    gate(&home, id, "go");

    let reply = conn
        .wait_id("again", Duration::from_secs(20))
        .expect("no answer");
    assert_eq!(code(&reply), "E_SESSION_EXISTS", "{reply}");
    assert_eq!(started(&home, id).len(), 1);
}

#[test]
fn what_the_extension_relies_on() {
    let (home, _daemon, mut conn) = talking("conv-extension");
    let reply = say(&mut conn, "ch_0c0000ff", "hi", Some("required"));
    assert_eq!(code(&reply), "E_NOT_FOUND", "{reply}");
    assert_eq!(reply["error"]["message"], "unknown child", "{reply}");

    let id = "ch_0c000012";
    let reply = start(&home, &mut conn, id, &new_child(id), Some("fresh"));
    assert_eq!(code(&reply), "accepted", "{reply}");
    let seen = looked_up(&mut conn, id);
    assert_eq!(seen["residency"], "warm", "{seen}");
    assert_eq!(seen["session_file"], json!(archived_file(&home, id)));
    let reply = say(&mut conn, id, "task", Some("fresh"));
    assert_eq!(code(&reply), "accepted", "{reply}");
}

#[test]
fn an_unknown_conversation_value_is_refused() {
    let (home, _daemon, mut conn) = talking("conv-value");
    let id = "ch_0c000013";
    for value in ["resume", "", "Fresh"] {
        let reply = start(&home, &mut conn, id, &new_child(id), Some(value));
        assert_eq!(code(&reply), "E_BAD_REQUEST", "{reply}");
    }
    assert!(started(&home, id).is_empty());
    start(&home, &mut conn, id, &new_child(id), None);
    for op in ["prompt", "abort"] {
        let reply = conn.request(input_request(id, op, "x", Some("resume")));
        assert_eq!(code(&reply), "E_BAD_REQUEST", "{reply}");
    }
    assert!(got(&home, id).is_empty());
}

/// A caller that states nothing is served as before the field: what it names
/// goes to pi as sent, there or not.
#[test]
fn a_request_without_the_field_is_started_as_before_it() {
    let (home, _daemon, mut conn) = talking("conv-unsaid");
    let id = "ch_0c000014";
    let lost = home.path.join("lost.jsonl");
    let reply = resume(&home, &mut conn, id, &lost, None);
    assert_eq!(code(&reply), "accepted", "{reply}");
    assert_eq!(started(&home, id), [resume_args(&lost)]);
    let reply = say(&mut conn, id, "task", None);
    assert_eq!(code(&reply), "accepted", "{reply}");
    park(&mut conn, id);
    fs::remove_file(&lost).unwrap();
    let reply = say(&mut conn, id, "more", None);
    assert_eq!(code(&reply), "accepted", "{reply}");
    assert_eq!(started(&home, id)[1], resume_args(&lost));
}

/// What `pi-famulus top` sends when a user types, or looks.
fn from_top(conn: &mut Conn, child: &str, op: &str) -> Value {
    let request = pi_famulus::top::live::input_request(String::new(), child, op, "typed");
    conn.request(serde_json::to_value(request).unwrap())
}

#[test]
fn typing_in_top_into_a_child_whose_conversation_is_lost_starts_no_empty_one() {
    let (home, _daemon, mut conn) = talking("conv-top");
    let id = "ch_0c000015";
    let file = parked_with_conversation(&home, &mut conn, id);
    fs::remove_file(file).unwrap();
    let mut top = home.connect();
    top.hello_cli();

    let reply = from_top(&mut top, id, "prompt");
    assert_eq!(code(&reply), "E_NO_SESSION", "{reply}");
    assert_eq!(started(&home, id).len(), 1);

    // As the view opens: its reads start the child, stating nothing, and what
    // is typed then still has no conversation to reach.
    let reply = from_top(&mut top, id, "get_state");
    assert_eq!(code(&reply), "accepted", "{reply}");
    for op in ["prompt", "prompt_steer", "prompt_follow"] {
        let reply = from_top(&mut top, id, op);
        assert_eq!(code(&reply), "E_NO_SESSION", "{reply}");
    }
    assert_eq!(got(&home, id), ["task"]);
}

/// A stand-in that does not finish when its stdin closes: it waits for the
/// file `FAKE_RELEASE`. With `FAKE_SILENT` it never answers, so it stays
/// starting; otherwise a prompt begins a turn that does not end, unless
/// `FAKE_PROMPT` says to answer it and announce no turn (`unannounced`), or
/// not to answer it (`unanswered`).
const LINGERING_PI: &str = r#"
import json, os, sys, time
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
silent = os.environ.get("FAKE_SILENT") == "1"
prompted = os.environ.get("FAKE_PROMPT")
for raw in sys.stdin:
    msg = json.loads(raw)
    if silent or (msg.get("type") == "prompt" and prompted == "unanswered"):
        open(os.environ["FAKE_ASKED"], "w").close()
        continue
    emit({"type": "response", "id": msg.get("id"), "success": True,
          "data": {"isStreaming": False, "disposition": "started"}})
    if msg.get("type") == "prompt" and prompted != "unannounced":
        emit({"type": "agent_start"})
deadline = time.time() + 90
while not os.path.exists(os.environ["FAKE_RELEASE"]) and time.time() < deadline:
    time.sleep(0.02)
"#;

/// The spawn request of a lingering child of `sess-linger`.
fn lingering_spawn(home: &Home, silent: bool) -> Value {
    let script = home.path.join("lingering-pi.py");
    fs::write(&script, LINGERING_PI).unwrap();
    let mut env = task_env();
    env["FAKE_RELEASE"] = json!(home.path.join("release"));
    env["FAKE_ASKED"] = json!(home.path.join("asked"));
    env["FAKE_SILENT"] = json!(if silent { "1" } else { "0" });
    json!({
        "type": "agent_spawn", "child_id": "ch_linger", "run_id": "run_hosted",
        "name": "worker", "argv": ["python3", script], "cwd": "/tmp", "env": env,
    })
}

/// With every connection gone and the parked child's process still there, the
/// daemon stays past the idle time; once the process is done, it exits.
fn exits_only_once_the_process_is_done(home: &Home, daemon: &mut DaemonChild, conn: Conn) {
    drop(conn);
    let events = home.path.join("sessions/sess-linger/events.jsonl");
    assert!(
        poll_true(Duration::from_secs(10), || fs::read_to_string(&events)
            .is_ok_and(|log| log.contains("session.disconnect"))),
        "the parent never disconnected"
    );
    // No idle countdown at all: a timer armed by the disconnect would be
    // listed until it is stepped. Nor after the idle time has gone by.
    for step in [0, 6_000] {
        home.advance_now(step);
        home.settle();
        let clock = clock_request(&home.path, json!({"type": "clock_status"}));
        let pending = clock["pending"].as_array().unwrap();
        assert!(
            pending.iter().all(|t| t["label"] != "idle"),
            "counting down to an exit with a parked child's process there: {clock}"
        );
        assert!(daemon.try_wait().unwrap().is_none());
    }
    fs::write(home.path.join("release"), "").unwrap();
    assert!(
        poll_true(Duration::from_secs(10), || {
            if daemon.try_wait().unwrap().is_some() {
                return true;
            }
            // The last step may find the daemon gone.
            let _ = std::panic::catch_unwind(|| home.advance_now(1_000));
            false
        }),
        "daemon did not idle out once the child's process was done"
    );
}

#[test]
fn a_child_parked_in_a_turn_holds_off_the_idle_exit_until_its_process_is_done() {
    let home = Home::new("hosted-parked-turn");
    let mut daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-linger");
    conn.request_ok(lingering_spawn(&home, false));
    conn.request_ok(json!({
        "type": "agent_input", "child_id": "ch_linger", "op": "prompt",
        "text": "hi", "source": "parent",
    }));
    conn.request_ok(json!({"type": "agent_park", "child_id": "ch_linger"}));
    exits_only_once_the_process_is_done(&home, &mut daemon, conn);
}

#[test]
fn a_child_parked_while_starting_holds_off_the_idle_exit_until_its_process_is_done() {
    let home = Home::new("hosted-parked-start");
    let mut daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-linger");
    let mut spawn = lingering_spawn(&home, true);
    spawn["v"] = json!(1);
    spawn["id"] = json!("spawn");
    conn.send(&spawn);
    let asked = home.path.join("asked");
    assert!(
        poll_true(Duration::from_secs(10), || asked.exists()),
        "the child was never asked for its state"
    );
    conn.request_ok(json!({"type": "agent_park", "child_id": "ch_linger"}));
    exits_only_once_the_process_is_done(&home, &mut daemon, conn);
}

/// Start a lingering child with `FAKE_PROMPT` set to `prompted`.
fn spawn_lingering(home: &Home, conn: &mut Conn, prompted: &str) -> Value {
    let mut spawn = lingering_spawn(home, false);
    spawn["env"]["FAKE_PROMPT"] = json!(prompted);
    conn.request_ok(spawn)
}

/// The id `lingering_spawn` gives its child.
const LINGERING: &str = "ch_linger";

#[test]
fn a_child_parked_before_its_turn_is_announced_holds_off_the_idle_exit() {
    let home = Home::new("parked-unannounced");
    let mut daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-linger");
    spawn_lingering(&home, &mut conn, "unannounced");
    conn.request_ok(json!({
        "type": "agent_input", "child_id": LINGERING, "op": "prompt",
        "text": "hi", "source": "parent",
    }));
    conn.request_ok(json!({"type": "agent_park", "child_id": LINGERING}));
    exits_only_once_the_process_is_done(&home, &mut daemon, conn);
}

#[test]
fn a_child_parked_before_its_prompt_is_answered_holds_off_the_idle_exit() {
    let home = Home::new("parked-unanswered");
    let mut daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-linger");
    spawn_lingering(&home, &mut conn, "unanswered");
    send_as(
        &mut conn,
        "asking",
        json!({
            "type": "agent_input", "child_id": LINGERING, "op": "prompt",
            "text": "hi", "source": "parent",
        }),
    );
    let asked = home.path.join("asked");
    assert!(
        poll_true(Duration::from_secs(10), || asked.exists()),
        "the child never read its prompt"
    );
    conn.request_ok(json!({"type": "agent_park", "child_id": LINGERING}));
    exits_only_once_the_process_is_done(&home, &mut daemon, conn);
}

#[test]
fn a_parked_idle_child_holds_off_the_idle_exit_until_its_process_is_done() {
    let home = Home::new("parked-idle");
    let mut daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-linger");
    conn.request_ok(lingering_spawn(&home, false));
    conn.request_ok(json!({"type": "agent_park", "child_id": LINGERING}));
    exits_only_once_the_process_is_done(&home, &mut daemon, conn);
}

/// The park's deadline bounds how long a process that stays holds off the
/// idle exit.
#[test]
fn a_parked_child_that_never_exits_is_ended_and_the_daemon_idles_out() {
    let home = Home::new("parked-stuck");
    let mut daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-linger");
    let spawned = conn.request_ok(lingering_spawn(&home, false));
    let child = spawned["pid"].as_u64().unwrap() as u32;
    conn.request_ok(json!({"type": "agent_park", "child_id": LINGERING}));
    drop(conn);
    let events = home.path.join("sessions/sess-linger/events.jsonl");
    assert!(
        poll_true(Duration::from_secs(10), || fs::read_to_string(&events)
            .is_ok_and(|log| log.contains("session.disconnect"))),
        "the parent never disconnected"
    );

    // Short of the deadline, which the first tick after the park sets.
    for _ in 0..29 {
        home.advance_now(1_000);
        home.settle();
    }
    assert!(pid_running(child), "ended before its time");
    let clock = clock_request(&home.path, json!({"type": "clock_status"}));
    let pending = clock["pending"].as_array().unwrap();
    assert!(
        pending.iter().all(|t| t["label"] != "idle"),
        "counting down to an exit with a parked child's process there: {clock}"
    );
    // Nor already on its way out: a daemon shutting down refuses a hello.
    let mut again = home.connect();
    let hello = again.hello_cli();
    assert_eq!(hello["ok"], json!(true), "exiting under a process: {hello}");
    drop(again);

    assert!(
        poll_true(Duration::from_secs(20), || {
            if daemon.try_wait().unwrap().is_some() {
                return true;
            }
            let _ = std::panic::catch_unwind(|| home.advance_now(1_000));
            false
        }),
        "daemon did not idle out"
    );
    assert!(!pid_running(child), "left its process behind");
}

/// Says which launch it is on stderr. The first exits cleanly when its stdin
/// closes; a later one fails at its first prompt.
const COMPLAINING_PI: &str = r#"
import json, os, sys
first = not os.path.exists(os.environ["LAUNCHED"])
open(os.environ["LAUNCHED"], "w").close()
sys.stderr.write("from the %s process\n" % ("first" if first else "second"))
sys.stderr.flush()
for raw in sys.stdin:
    msg = json.loads(raw)
    if msg.get("type") == "prompt":
        sys.exit(3)
    sys.stdout.write(json.dumps({"type": "response", "id": msg.get("id"), "success": True, "data": {}}) + "\n")
    sys.stdout.flush()
"#;

#[test]
fn a_failure_reports_only_its_own_processs_stderr() {
    let home = Home::new("hosted-stderr");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-stderr");
    let script = home.path.join("complaining-pi.py");
    fs::write(&script, COMPLAINING_PI).unwrap();
    let mut env = task_env();
    env["LAUNCHED"] = json!(home.path.join("launched"));
    let spawn = json!({
        "type": "agent_spawn", "child_id": "ch_0000002a", "run_id": "run_hosted",
        "name": "worker", "argv": ["python3", script], "cwd": "/tmp", "env": env,
    });
    conn.request_ok(spawn.clone());
    conn.request_ok(json!({"type": "agent_park", "child_id": "ch_0000002a"}));
    conn.request_ok(spawn);
    input(&mut conn, "ch_0000002a", "prompt", "parent");

    let events = home.path.join("sessions/sess-stderr/events.jsonl");
    let error = poll_until(Duration::from_secs(5), || {
        fs::read_to_string(&events)
            .ok()?
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|event| event["type"] == "agent.exit")
            .map(|event| event["error"].as_str().unwrap_or_default().to_string())
    })
    .expect("the failed process's exit");
    assert_eq!(error, "from the second process\n");
}

// Shells waiting for load: they have no process, so ending one signals nothing.

/// A daemon with the load pinned far over its limit: one heavy shell runs,
/// the next wait. It leads a process group of its own, as a detached daemon
/// does, so that one that signalled its own group would not take the test run
/// with it.
fn start_loaded_daemon(home: &Home) -> DaemonChild {
    // By host load alone, whatever the managed shells amount to.
    fs::write(home.path.join("config.json"), r#"{"loadPolicy":"host"}"#).unwrap();
    let child = famulus_command(BIN)
        .arg("--home")
        .arg(&home.path)
        .arg("daemon")
        .env(
            "PI_FAMULUS_TEST_CLOCK",
            if home.manual { "manual" } else { "" },
        )
        .env("PI_FAMULUS_TEST_OWNER", test_owner())
        .env("PI_FAMULUS_TEST_LOAD", "100")
        .env("PI_FAMULUS_TEST_NCPU", "4")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");
    let daemon = home.adopt(child);
    assert!(
        poll_true(Duration::from_secs(20), || {
            home.pidfile_pid() == Some(daemon.id()) && Transport::connect(&home.path).is_ok()
        }),
        "the daemon did not come up"
    );
    daemon
}

fn shell_request(command: &str) -> Value {
    json!({
        "type": "start", "kind": "shell", "command": command, "cwd": "/tmp",
        "env": task_env(), "run_in_background": true,
    })
}

/// Start a lightweight shell that stays: it is never queued.
fn running_shell(conn: &mut Conn) -> String {
    let started = conn.request_ok(shell_request("tail -f /dev/null"));
    assert!(started["pid"].as_u64().is_some_and(|p| p > 0), "{started}");
    started["task_id"].as_str().unwrap().to_string()
}

/// Queue a shell that would create `marker` if it were ever started.
fn queued_shell(conn: &mut Conn, mut request: Value, marker: &std::path::Path) -> String {
    request["command"] = json!(format!("touch '{}'; sleep 300", marker.display()));
    let started = conn.request_ok(request);
    assert_eq!(started["queued"], json!(true), "{started}");
    started["task_id"].as_str().unwrap().to_string()
}

/// A second connection that waits for `task` to end.
fn waiter(home: &Home, task: &str) -> Conn {
    let mut conn = home.connect();
    conn.hello(json!({"type": "hello", "client_kind": "cli"}));
    send_as(
        &mut conn,
        "waiting",
        json!({"type": "wait", "task_id": task, "budget_ms": 60_000}),
    );
    // Answered after the wait was read.
    conn.request_ok(json!({"type": "status"}));
    conn
}

/// The task left the queue as stopped, and whoever waited for it was told.
fn assert_cancelled(home: &Home, waiter: &mut Conn, task: &str, reason: &str) {
    let ended = answer(waiter, "waiting");
    assert_eq!(ended["done"], json!(true), "{ended}");
    let record = home.record(task).expect("record");
    assert_eq!(
        (&record["status"], &record["end_reason"]),
        (&json!("killed"), &json!(reason)),
        "{record}"
    );
    assert_ne!(record["queued"], json!(true), "{record}");
}

/// Queue another shell behind whatever is left, then let the queue move:
/// once that one runs, one queued before it would have run too.
fn assert_never_started(home: &Home, conn: &mut Conn, running: &str, marker: &std::path::Path) {
    let after = home.path.join("after");
    queued_shell(conn, shell_request(""), &after);
    conn.request_ok(json!({"type": "stop", "task_id": running}));
    assert!(
        poll_true(Duration::from_secs(10), || after.exists()),
        "the queue did not move"
    );
    assert!(!marker.exists(), "the stopped shell was started");
}

fn expect_exit_event(conn: &mut Conn, task: &str) {
    let told = conn.wait_event(Duration::from_secs(10), |v| {
        v["event"] == "task_exited" && v["task_id"] == task
    });
    assert!(told.is_some(), "the session was not told of {task}");
}

#[test]
fn a_session_shutdown_cancels_its_queued_shell() {
    let home = Home::new("queued-session");
    let _daemon = start_loaded_daemon(&home);
    let mut other = home.connect();
    other.hello_ext("sess-other");
    let others = running_shell(&mut other);
    let mut conn = home.connect();
    conn.hello_ext("sess-gone");
    running_shell(&mut conn);
    let marker = home.path.join("ran");
    let queued = queued_shell(&mut conn, shell_request(""), &marker);
    let mut waiting = waiter(&home, &queued);

    conn.request_ok(json!({"type": "shutdown_session"}));

    // Still serving: a new session is taken and answered.
    let mut fresh = home.connect();
    fresh.hello_ext("sess-new");
    fresh.request_ok(json!({"type": "status"}));
    assert_cancelled(&home, &mut waiting, &queued, "session-end");
    expect_exit_event(&mut conn, &queued);
    assert_eq!(other.task(&others).unwrap()["status"], "running");
    assert_never_started(&home, &mut other, &others, &marker);
}

#[test]
fn a_failed_child_cancels_its_queued_shell() {
    let home = Home::new("queued-child");
    let _daemon = start_loaded_daemon(&home);
    let mut conn = home.connect();
    conn.hello_ext("sess-child");
    let spawned = spawn_fake(&home, &mut conn, "ch_queued01");
    let child_pid = spawned["pid"].as_u64().unwrap() as i32;
    assert!(child_pid > 1, "{spawned}");
    let running = running_shell(&mut conn);
    let marker = home.path.join("ran");
    let mut request = shell_request("");
    request["origin"] =
        json!({"via": "child-bash", "child_id": "ch_queued01", "run_id": "run_hosted"});
    let queued = queued_shell(&mut conn, request, &marker);
    let mut waiting = waiter(&home, &queued);

    assert_eq!(unsafe { libc::kill(child_pid, libc::SIGKILL) }, 0);

    assert_cancelled(&home, &mut waiting, &queued, "stopped:tool");
    expect_exit_event(&mut conn, &queued);
    assert_eq!(conn.task(&running).unwrap()["status"], "running");
    assert_never_started(&home, &mut conn, &running, &marker);
}

#[test]
fn a_manager_shutdown_cancels_the_queued_shells() {
    let home = Home::new("queued-shutdown");
    let mut daemon = start_loaded_daemon(&home);
    let mut conn = home.connect();
    conn.hello_ext("sess-down");
    running_shell(&mut conn);
    let marker = home.path.join("ran");
    let queued = queued_shell(&mut conn, shell_request(""), &marker);
    let mut waiting = waiter(&home, &queued);
    let mut cli = home.connect();
    cli.hello(json!({"type": "hello", "client_kind": "cli"}));

    cli.request_ok(json!({"type": "shutdown"}));

    assert_cancelled(&home, &mut waiting, &queued, "manager-shutdown");
    let mut status = None;
    assert!(
        poll_true(Duration::from_secs(20), || {
            status = daemon.try_wait().unwrap();
            if status.is_none() && home.manual {
                // The last step may find the daemon gone.
                let _ = std::panic::catch_unwind(|| home.advance_now(1_000));
            }
            status.is_some()
        }),
        "the daemon did not exit"
    );
    assert!(status.unwrap().success(), "{status:?}");
    assert!(!marker.exists(), "the stopped shell was started");
}
