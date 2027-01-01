use super::{config, idle::SessionTarget, str_field, Runtime};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub fn socket_path() -> PathBuf {
    if let Some(path) = std::env::var_os("HERDR_SOCKET_PATH") {
        return path.into();
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| config::home().join(".config"))
        .join("herdr");
    match std::env::var("HERDR_SESSION") {
        Ok(name) if !name.is_empty() && name != "default" => {
            base.join("sessions").join(name).join("herdr.sock")
        }
        _ => base.join("herdr.sock"),
    }
}
pub async fn call(method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
    call_at(&socket_path(), method, params, timeout).await
}
async fn call_at(
    path: &std::path::Path,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, String> {
    #[cfg(unix)]
    {
        let id = uuid::Uuid::new_v4().to_string();
        let line = tokio::time::timeout(timeout, async {
            let mut stream = tokio::net::UnixStream::connect(path)
                .await
                .map_err(|e| format!("herdr not available: {e}"))?;
            let mut line = json!({"id":id,"method":method,"params":params}).to_string();
            line.push('\n');
            stream
                .write_all(line.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            let mut reader = BufReader::new(stream).take((1 << 20) + 1);
            let mut line = String::new();
            reader
                .read_line(&mut line)
                .await
                .map_err(|e| e.to_string())?;
            Ok::<_, String>(line)
        })
        .await
        .map_err(|_| "Herdr timed out".to_string())??;
        if line.len() > (1 << 20) {
            return Err("Herdr response exceeds frame limit".into());
        }
        let v: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        if v.get("error").is_some_and(|e| !e.is_null()) {
            return Err(format!(
                "herdr {}: {}",
                str_field(&v["error"], "code"),
                str_field(&v["error"], "message")
            ));
        }
        if v["id"] != id || v.get("result").is_none() {
            return Err("invalid Herdr response".into());
        }
        Ok(v["result"].clone())
    }
    #[cfg(not(unix))]
    {
        let _ = (path, method, params, timeout);
        Err("Herdr native IPC supports Linux/macOS only".into())
    }
}
use tokio::io::AsyncReadExt;
async fn quick(method: &str, params: Value) -> Result<Value, String> {
    call(method, params, Duration::from_secs(8)).await
}
async fn panes() -> Result<Vec<Value>, String> {
    let result = quick("pane.list", json!({})).await?;
    Ok(result["panes"].as_array().cloned().unwrap_or_default())
}
fn native_ids(pane: &Value) -> Vec<String> {
    let s = &pane["agent_session"];
    let mut value = str_field(s, "value").to_string();
    if value.is_empty() {
        return vec![];
    }
    if str_field(s, "kind") == "path" {
        value = PathBuf::from(&value)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if str_field(s, "agent") == "codex" {
            value = value
                .get(value.len().saturating_sub(36)..)
                .unwrap_or("")
                .to_string();
            if uuid::Uuid::parse_str(&value).is_err() {
                return vec![];
            }
        } else if let Some((_, suffix)) = value.rsplit_once('_') {
            value = suffix.to_string();
        }
    }
    match str_field(s, "agent") {
        "pi" => vec![format!("pi/pi-{value}"), format!("pi/{value}")],
        "claude" => vec![format!("claude/{value}")],
        "codex" => vec![format!("codex/{}", value.trim_start_matches("codex/"))],
        // deferred: map Herdr's agy session ID to an intercom ID
        // | impact: agy panes cannot be resolved to native intercom sessions
        // | trigger: a native Antigravity adapter publishes a stable session ID
        _ => vec![],
    }
}
pub async fn overlay(rt: &Runtime, rows: &mut Vec<Value>) {
    overlay_at(&socket_path(), &rt.machine, &rt.cfg.name, rows).await;
}
// The directory is read on every send and listing; a wedged Herdr may delay it
// by at most this budget rather than by every per-pane request timeout.
const OVERLAY_BUDGET: Duration = Duration::from_secs(2);
async fn overlay_at(
    path: &std::path::Path,
    machine: &str,
    machine_name: &str,
    rows: &mut Vec<Value>,
) {
    let deadline = tokio::time::Instant::now() + OVERLAY_BUDGET;
    let remaining = || deadline.saturating_duration_since(tokio::time::Instant::now());
    let Ok(listed) = call_at(path, "pane.list", json!({}), remaining()).await else {
        return;
    };
    let panes = listed["panes"].as_array().cloned().unwrap_or_default();
    let local = |row: &Value| {
        let row_machine = str_field(row, "machine_id");
        row_machine.is_empty() || row_machine == machine
    };
    let mut used = HashSet::new();
    let mut bound_panes = HashSet::new();
    let mut claims = HashMap::<String, Vec<usize>>::new();
    for (i, row) in rows.iter().enumerate().filter(|(_, row)| local(row)) {
        let pane = str_field(row, "herdr_pane_id");
        if !pane.is_empty() {
            claims.entry(pane.into()).or_default().push(i);
        }
    }
    for pane in &panes {
        let pid = str_field(pane, "pane_id");
        let candidates = if let Some(indices) = claims.get(pid).filter(|v| v.len() == 1) {
            indices.clone()
        } else {
            let ids = native_ids(pane);
            rows.iter()
                .enumerate()
                .filter(|(i, r)| {
                    local(r) && !used.contains(i) && ids.iter().any(|id| id == str_field(r, "id"))
                })
                .map(|(i, _)| i)
                .collect()
        };
        if candidates.len() == 1 {
            let index = candidates[0];
            if used.insert(index) {
                bound_panes.insert(pid.to_string());
                rows[index]["herdr_pane_id"] = pane["pane_id"].clone();
                rows[index]["herdr_workspace_id"] = pane["workspace_id"].clone();
                rows[index]["herdr_status"] = pane["agent_status"].clone();
            }
        }
    }
    for pane in &panes {
        if str_field(pane, "agent") != "claude" || !pane["agent_session"].is_null() {
            continue;
        }
        let candidates = rows
            .iter()
            .enumerate()
            .filter(|(i, r)| {
                local(r)
                    && !used.contains(i)
                    && str_field(r, "harness") == "claude"
                    && r["pid"].as_u64().unwrap_or(0) > 0
            })
            .map(|(i, r)| (i, r["pid"].as_u64().unwrap()))
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            break;
        }
        if remaining().is_zero() {
            break;
        }
        if let Ok(result) = call_at(
            path,
            "pane.process_info",
            json!({"pane_id":pane["pane_id"]}),
            remaining(),
        )
        .await
        {
            for process in result["process_info"]["foreground_processes"]
                .as_array()
                .into_iter()
                .flatten()
            {
                for (index, pid) in &candidates {
                    if process["pid"].as_u64() == Some(*pid) && used.insert(*index) {
                        bound_panes.insert(str_field(pane, "pane_id").to_string());
                        rows[*index]["herdr_pane_id"] = pane["pane_id"].clone();
                        rows[*index]["herdr_workspace_id"] = pane["workspace_id"].clone();
                        rows[*index]["herdr_status"] = pane["agent_status"].clone();
                    }
                }
            }
        }
    }
    for row in rows.iter_mut().filter(|row| local(row)) {
        let pane_id = str_field(row, "herdr_pane_id");
        if str_field(row, "harness") != "pi" || pane_id.is_empty() {
            continue;
        }
        let Some(pane) = panes
            .iter()
            .find(|pane| str_field(pane, "pane_id") == pane_id)
        else {
            row["status"] = json!("offline");
            continue;
        };
        let current = native_ids(pane);
        if current.is_empty() {
            continue;
        }
        if current.iter().any(|id| id == str_field(row, "id")) {
            if str_field(row, "herdr_status").is_empty() {
                row["herdr_status"] = pane["agent_status"].clone();
                row["herdr_workspace_id"] = pane["workspace_id"].clone();
            }
        } else {
            row["status"] = json!("offline");
        }
    }
    let mut seen = rows
        .iter()
        .filter(|row| local(row))
        .map(|row| str_field(row, "id").to_string())
        .collect::<HashSet<_>>();
    for pane in &panes {
        let agent = str_field(pane, "agent");
        let pane_id = str_field(pane, "pane_id");
        if agent.is_empty() || bound_panes.contains(pane_id) {
            continue;
        }
        let cwd = if str_field(pane, "cwd").is_empty() {
            str_field(pane, "foreground_cwd")
        } else {
            str_field(pane, "cwd")
        };
        if agent == "codex" {
            let Some(id) = native_ids(pane)
                .into_iter()
                .find(|id| id.starts_with("codex/"))
            else {
                continue;
            };
            if !seen.insert(id.clone()) {
                continue;
            }
            rows.push(json!({
                "id":id,"harness":"codex","status":"offline","cwd":cwd,
                "machine_id":machine,"machine_name":machine_name,
                "herdr_pane_id":pane_id,"herdr_workspace_id":pane["workspace_id"],
                "herdr_status":pane["agent_status"]
            }));
            continue;
        }
        let name = if str_field(pane, "label").is_empty() {
            agent
        } else {
            str_field(pane, "label")
        };
        rows.push(json!({
            "id":pane_id,"name":name,"harness":agent,"cwd":cwd,
            "machine_id":machine,"machine_name":machine_name,
            "herdr_pane_id":pane_id,"herdr_workspace_id":pane["workspace_id"],
            "herdr_status":pane["agent_status"],"all":true
        }));
    }
}
async fn require(rt: &Runtime) -> Result<(), String> {
    quick("ping", json!({}))
        .await
        .map(|_| ())
        .map_err(|_| format!("herdr not available on {}", rt.machine))
}
/// Revalidates that `pane_id` still hosts the session `row` claims, right
/// before a relay peer drives it. Directory rows can go stale the moment a
/// user reassigns the pane to a shell or starts another agent in it; a relay
/// operation must never land in that pane. Native session ids are the primary
/// evidence; a Claude row without one falls back to its foreground-PID
/// evidence. Missing, mismatched, shell and offline associations are refused.
async fn revalidate_pane(row: &Value, pane_id: &str) -> Result<(), String> {
    let id = str_field(row, "id");
    if str_field(row, "status") == "offline" {
        return Err(format!("session {id} is offline"));
    }
    let listed = panes().await?;
    let Some(pane) = listed
        .iter()
        .find(|pane| str_field(pane, "pane_id") == pane_id)
    else {
        return Err(format!("session {id} pane {pane_id} no longer exists"));
    };
    let ids = native_ids(pane);
    if !ids.is_empty() {
        if ids.iter().any(|candidate| candidate == id) {
            return Ok(());
        }
        return Err(format!(
            "session {id} is no longer attached to pane {pane_id}"
        ));
    }
    if str_field(row, "harness") == "claude" && row["pid"].as_u64().unwrap_or(0) > 0 {
        if let Ok(result) = quick("pane.process_info", json!({ "pane_id": pane_id })).await {
            if result["process_info"]["foreground_processes"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|process| process["pid"].as_u64() == row["pid"].as_u64())
            {
                return Ok(());
            }
        }
        return Err(format!("session {id} no longer owns pane {pane_id}"));
    }
    Err(format!("pane {pane_id} no longer hosts session {id}"))
}
/// Whether `token` has the shape of a raw herdr pane or tab id, which herdr
/// 0.9.5 writes as `<workspace>:p<n>` / `<workspace>:t<n>` (e.g. `w1Q:p5T`).
/// The one place to change if herdr's id format changes.
fn looks_like_pane_id(token: &str) -> bool {
    token.contains(":p") || token.contains(":t")
}
async fn resolve_target(
    rt: &Runtime,
    target: SessionTarget<'_>,
    relay: bool,
) -> Result<(Value, Option<super::link::LinkId>), String> {
    if !target.requires_exact_id(relay) {
        return rt.resolve_directory_target(target.token, None).await;
    }
    // Rows carry machine labels: a fingerprint resolves as for `send`.
    if !relay && super::split_id_label(target.token).is_some_and(|(_, d)| crate::relay::manifest::fingerprint(d)) {
        return rt.resolve_with_link(target.token).await;
    }
    // Qualified targets must come from an exact directory row with its
    // accepted route. The general resolver can synthesize an offline row or
    // do a substring lookup, neither of which identifies a Herdr target.
    let (rows, routes) = rt.directory_with_routes().await;
    let row = target
        .exact_row(&rows)?
        .ok_or_else(|| format!("unknown session {:?}", target.token))?;
    let route = routes
        .get(&(target.id.into(), str_field(row, "machine_id").into()))
        .copied();
    Ok((row.clone(), route))
}
/// A relay peer may only drive panes that host a local agent session; raw pane
/// ids and Herdr-detected panes without an intercom session are local-only.
async fn pane_for(rt: &Runtime, token: &str, relay: bool) -> Result<String, String> {
    let target = SessionTarget::parse(token);
    match resolve_target(rt, target, relay).await {
        Ok((row, _))
            if super::remote_target(&row, &rt.machine) || relay && !rt.local_agent(&row) =>
        {
            Err(format!(
                "session {} is not a local agent session",
                str_field(&row, "id")
            ))
        }
        Ok((row, _)) if !str_field(&row, "herdr_pane_id").is_empty() => {
            let pane = str_field(&row, "herdr_pane_id").to_string();
            if relay {
                revalidate_pane(&row, &pane).await?;
            }
            Ok(pane)
        }
        Ok((row, _)) => Err(format!(
            "session {} is not in a herdr pane",
            str_field(&row, "id")
        )),
        Err(error) => {
            if !relay
                && !target.is_qualified()
                && looks_like_pane_id(token)
                && panes()
                    .await?
                    .iter()
                    .any(|p| str_field(p, "pane_id") == token)
            {
                return Ok(token.into());
            }
            Err(error)
        }
    }
}
fn agent_accepts_name(agent: &str) -> bool {
    matches!(agent, "pi" | "claude")
}

/// Pass the session name as `--name` only to agents that accept it, and only
/// if the caller hasn't already set one. Herdr gets the name separately.
fn agent_args(req: &Value) -> Vec<Value> {
    let mut args = req["args"].as_array().cloned().unwrap_or_default();
    if !agent_accepts_name(str_field(req, "agent")) {
        return args;
    }
    let named = args
        .iter()
        .any(|a| matches!(a.as_str(), Some("--name" | "-n")));
    if !named {
        args.splice(0..0, [json!("--name"), req["name"].clone()]);
    }
    args
}

/// Start the agent and answer with its intercom id and name. Herdr lists the
/// pane at once under a placeholder row keyed by the pane id; that row is not
/// addressable as a peer, so wait for the agent's own registration. The wait
/// stays under a relay call's 15s budget so a cross-machine add still answers;
/// past it the pane id is returned, as before.
pub(super) fn validate_work_mode(value: &str) -> Result<Option<&'static str>, String> {
    match value {
        "" => Ok(None),
        "orchestrate" => Ok(Some("orchestrate")),
        "focus" => Ok(Some("focus")),
        other => Err(format!(
            "work_mode {other:?} must be \"orchestrate\" or \"focus\""
        )),
    }
}

fn write_pane_work_mode(state_dir: &std::path::Path, pane: &str, mode: &str) -> Result<(), String> {
    if !pane
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        || pane.is_empty()
    {
        return Err(format!("invalid pane id {pane:?} for work_mode metadata"));
    }
    let dir = state_dir.join("work-modes");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("cannot create work-modes dir {}: {e}", dir.display()))?;
    let path = dir.join(format!("{pane}.json"));
    let body = serde_json::to_vec(&json!({ "pane_id": pane, "work_mode": mode }))
        .map_err(|e| format!("cannot encode work_mode metadata: {e}"))?;
    let tmp = dir.join(format!(".{pane}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, &body)
        .map_err(|e| format!("cannot write work_mode metadata {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .map_err(|e| format!("cannot commit work_mode metadata {}: {e}", path.display()))?;
    Ok(())
}

async fn start_agent(rt: &Runtime, req: &Value, pane: &str) -> Result<(String, String), String> {
    if let Some(mode) = validate_work_mode(str_field(req, "work_mode"))? {
        write_pane_work_mode(&rt.cfg.state_dir, pane, mode)?;
    }
    quick(
        "agent.start",
        json!({"name":req["name"],"kind":req["agent"],"pane_id":pane,"args":agent_args(req)}),
    )
    .await?;
    // deferred: make the registration wait aware of agy
    // | impact: local agy launches wait for the timeout and return a pane ID, not an intercom ID
    // | trigger: a native Antigravity adapter provides local registration
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    // Only a local registration of the agent kind just started can be it: a
    // row from another machine may carry the same pane id.
    let started = |r: &Value| {
        let owner = str_field(r, "machine_id");
        (owner.is_empty() || owner == rt.machine)
            && str_field(r, "harness") == str_field(req, "agent")
            && str_field(r, "herdr_pane_id") == pane
            && str_field(r, "id") != pane
    };
    while tokio::time::Instant::now() < deadline {
        if let Some(row) = rt.directory().await.iter().find(|r| started(r)) {
            return Ok((str_field(row, "id").into(), str_field(row, "name").into()));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok((pane.into(), str_field(req, "name").into()))
}
/// Whether `pane`'s own shell has its terminal back: herdr's
/// `pane.process_info` names the terminal's foreground process group, which
/// is the shell's own group (`shell_pid`) exactly when nothing else runs in
/// the foreground; any foreground job, an agent included, takes the group
/// over. herdr 0.9.5 lists an idle shell itself as a foreground process, so
/// the process list alone cannot tell idle from busy. `None` when herdr does
/// not say.
fn shell_has_terminal(process_info: &Value) -> Option<bool> {
    let info = &process_info["process_info"];
    let shell = info["shell_pid"].as_u64()?;
    let group = info["foreground_process_group_id"].as_u64()?;
    Some(shell == group)
}
/// `pane.process_info` for `pane`; herdr selects the pane by `pane_id` only
/// and answers for the focused pane without it.
async fn process_info(pane: &str) -> Result<Value, String> {
    quick("pane.process_info", json!({ "pane_id": pane })).await
}
/// How long `session rm` waits after ctrl+c before sending ctrl+d: a pi
/// was still running 3s after one ctrl+c, so waiting longer for it only
/// delays the stop (the ctrl+c still gets to cancel a turn first).
const PI_CTRL_C_WAIT_SECS: u64 = 3;
const CTRL_C_WAIT_SECS: u64 = 10;
/// What holds a pane's terminal while `session rm` waits for its agent.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Foreground {
    /// The pane's shell has it back (or the pane is gone, or herdr cannot be
    /// asked: later steps check the pane again).
    Shell,
    /// A process group other than the agent's has it: something the user
    /// started there. Nothing herdr reports later changes that the pane is
    /// left open, so this is decided at once.
    Other,
    /// The agent (or something herdr cannot tell apart from it) still has it.
    Agent,
}
fn foreground_group(process_info: &Value) -> Option<u64> {
    process_info["process_info"]["foreground_process_group_id"].as_u64()
}
/// The process group in `pane`'s foreground before the stop, when it is not
/// the shell's: the agent's, to tell it from whatever runs there later.
async fn agent_group(pane: &str) -> Option<u64> {
    match process_info(pane).await {
        Ok(r) if shell_has_terminal(&r) == Some(false) => foreground_group(&r),
        _ => None,
    }
}
/// Waits up to `seconds` for the agent (process group `agent`, when known)
/// to leave `pane`'s foreground, returning as soon as it has.
async fn wait_exited(pane: &str, seconds: u64, agent: Option<u64>) -> Foreground {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
    loop {
        match process_info(pane).await {
            Ok(r) => match shell_has_terminal(&r) {
                Some(true) => return Foreground::Shell,
                Some(false) if agent.is_some() && foreground_group(&r) != agent => {
                    return Foreground::Other
                }
                _ => {}
            },
            Err(_) => return Foreground::Shell,
        }
        if tokio::time::Instant::now() >= deadline {
            return Foreground::Agent;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
/// The pane `session rm` may still act on after stopping the agent in `pane`.
/// An agent that exited took its registration with it, so its id no longer
/// resolves; its pane is then still ours while it hosts no agent. `None`
/// means the pane is already gone. Errors say what `done` already did.
async fn pane_after_stop(
    rt: &Runtime,
    target: &str,
    relay: bool,
    pane: &str,
    stopped: &[String],
    closing: bool,
    done: &str,
) -> Result<Option<String>, String> {
    // The target counts only while it still resolves to the pane that was
    // stopped: a name can move to another session in another pane.
    let error = match pane_for(rt, target, relay).await {
        Ok(current) if current == pane => return Ok(Some(current)),
        Ok(other) => format!("{target} now resolves to pane {other}"),
        Err(error) => error,
    };
    let listed = panes()
        .await
        .map_err(|e| format!("{done}, then could not list panes: {e}"))?;
    match listed.iter().find(|p| str_field(p, "pane_id") == pane) {
        None => Ok(None),
        Some(p) if !hosts_agent(p) => {
            if pane_busy(pane).await {
                return Err(format!(
                    "{done}; pane {pane} hosts no agent but runs a foreground process; left it open"
                ));
            }
            Ok(Some(pane.into()))
        }
        // herdr still names the agent that was stopped (the same session id
        // as before the keys). Before the close that is the agent itself,
        // still running; at the close, with the shell in the foreground, it
        // is a stale report of the agent just stopped.
        Some(p) if same_agent(p, stopped) => {
            if closing && pane_busy(pane).await {
                return Err(format!(
                    "{done}; pane {pane} runs something other than its shell in the foreground; left it open"
                ));
            }
            Ok(Some(pane.into()))
        }
        Some(_) => Err(format!(
            "{done}, but pane {pane} now hosts another agent; left it open ({error})"
        )),
    }
}
fn hosts_agent(pane: &Value) -> bool {
    !native_ids(pane).is_empty() || !str_field(pane, "agent").is_empty()
}
/// Whether herdr identifies the agent in `pane` as one of `stopped`, the
/// session ids it reported for the pane before the stop.
fn same_agent(pane: &Value, stopped: &[String]) -> bool {
    native_ids(pane).iter().any(|id| stopped.contains(id))
}
/// herdr 0.9.5 kept listing an exited pi (`agent` and `agent_session`) for
/// 0.06-0.35s after its pid died, while its shell already had the terminal.
/// After the agent exits, `session rm` waits this long, about six times the
/// worst lag seen, for the report to clear before judging the pane.
const AGENT_REPORT_CLEAR: Duration = Duration::from_secs(2);
/// Waits, up to [`AGENT_REPORT_CLEAR`], until herdr no longer lists an agent
/// in `pane` (or the pane is gone, or herdr cannot be asked). Called only
/// once the shell has the terminal back. The wait can change the outcome:
/// within it the stale report may clear, or another agent may replace it.
async fn wait_report_cleared(pane: &str) {
    let deadline = tokio::time::Instant::now() + AGENT_REPORT_CLEAR;
    loop {
        match panes().await {
            Ok(listed) => match listed.iter().find(|p| str_field(p, "pane_id") == pane) {
                Some(p) if hosts_agent(p) => {}
                _ => return,
            },
            Err(_) => return,
        }
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
/// Whether the user may be working in `pane`: something other than its
/// shell has the terminal, or herdr cannot say.
// deferred: background jobs of an idle shell | impact: herdr reports only the foreground
// group, so a pane whose shell has the terminal while it runs `cmd &` reads idle, and closing
// it ends those jobs | trigger: herdr reports a pane's background jobs, or such a loss is seen
pub(super) async fn pane_busy(pane: &str) -> bool {
    match process_info(pane).await {
        Ok(r) => shell_has_terminal(&r) != Some(true),
        Err(_) => true,
    }
}
/// What a pane holds, judged against the session ids `ids` a caller knows
/// for its agent. Only herdr's own identification of the agent counts: a
/// registration row's `herdr_pane_id` is an environment variable of the
/// registering process, not a fact about the pane.
#[derive(Debug, PartialEq)]
pub(super) enum PaneView {
    Gone,
    /// Hosts no agent.
    Vacant,
    /// Hosts an agent herdr identifies as one of `ids`.
    Ours,
    /// Hosts an agent herdr identifies as someone else, or not a pi.
    Foreign,
    /// Hosts a pi agent herdr has not identified.
    Unidentified,
}
pub(super) async fn view_pane(pane: &str, ids: &[String]) -> Result<PaneView, String> {
    let listed = panes().await?;
    let Some(p) = listed.iter().find(|p| str_field(p, "pane_id") == pane) else {
        return Ok(PaneView::Gone);
    };
    Ok(classify(p, ids))
}
fn classify(p: &Value, ids: &[String]) -> PaneView {
    let native = native_ids(p);
    if !native.is_empty() {
        return if native.iter().any(|id| ids.contains(id)) {
            PaneView::Ours
        } else {
            PaneView::Foreign
        };
    }
    match str_field(p, "agent") {
        "" => PaneView::Vacant,
        "pi" => PaneView::Unidentified,
        _ => PaneView::Foreign,
    }
}
/// Waits, up to `bound`, while herdr does not identify `pane`'s agent (it
/// lists no agent, or a pi it has not identified) and the session's own pi
/// (`pid`) holds the pane's foreground. herdr identifies a pi only once the
/// pi reports to it, which can come after the pi registered with this
/// daemon. Nothing is sent here. `false` only when the bound expired in that
/// state; any other view (identified, another agent, gone, a foreground that
/// is not `pid`, herdr not answering) returns `true` at once, for
/// `session_close` to judge.
pub(super) async fn await_identification(
    pane: &str,
    ids: &[String],
    pid: u32,
    bound: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + bound;
    loop {
        match view_pane(pane, ids).await {
            Ok(PaneView::Vacant | PaneView::Unidentified)
                if runs_in_foreground(pane, pid).await => {}
            _ => return true,
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
/// Whether `pid` is in `pane`'s foreground, with the shell not holding it.
async fn runs_in_foreground(pane: &str, pid: u32) -> bool {
    match process_info(pane).await {
        Ok(r) => {
            shell_has_terminal(&r) == Some(false)
                && r["process_info"]["foreground_processes"]
                    .as_array()
                    .is_some_and(|ps| ps.iter().any(|p| p["pid"].as_u64() == Some(u64::from(pid))))
        }
        Err(_) => false,
    }
}
/// The session ids herdr reports for the pi agent in `pane`, if any.
pub(super) async fn pane_pi_ids(pane: &str) -> Result<Vec<String>, String> {
    Ok(panes()
        .await?
        .iter()
        .find(|p| str_field(p, "pane_id") == pane && str_field(p, "agent") == "pi")
        .map(native_ids)
        .unwrap_or_default())
}
/// `session_close` for a caller that knows which agent it means (`ids`):
/// keys go to `pane` only while herdr identifies its agent as one of `ids`.
async fn require_ours(pane: &str, ids: &[String], done: &str) -> Result<(), String> {
    match view_pane(pane, ids).await {
        Ok(PaneView::Ours) => Ok(()),
        Ok(view) => Err(format!(
            "{done}; pane {pane} does not host an agent identified as this session ({view:?}); left it untouched"
        )),
        Err(e) => Err(format!("{done}; could not list panes ({e}); left pane {pane} untouched")),
    }
}
/// The close at the end of such a stop, which itself just found the pane
/// `Ours` and sent the keys: the pane may hold that agent still, or nothing
/// once it exited, but never another agent or the user's running process.
async fn require_closable(pane: &str, ids: &[String], done: &str) -> Result<(), String> {
    match view_pane(pane, ids).await {
        Ok(PaneView::Ours) => Ok(()),
        Ok(PaneView::Vacant) if !pane_busy(pane).await => Ok(()),
        Ok(view) => Err(format!(
            "{done}; pane {pane} now holds {view:?} or a foreground process; left it open"
        )),
        Err(e) => Err(format!(
            "{done}; could not list panes ({e}); left pane {pane} open"
        )),
    }
}
/// Flags a relay peer may pass to an agent it starts here. Anything else could
/// disable permission prompts or load peer-chosen code (settings, extensions).
pub(super) fn relay_agent_args(args: &Value) -> Result<(), String> {
    let args = match args {
        Value::Null => return Ok(()),
        Value::Array(args) => args,
        _ => return Err("session args must be an array of strings".into()),
    };
    let model = |value: &str| {
        !value.is_empty()
            && !value.starts_with('-')
            && value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._:/-".contains(c))
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let arg = arg
            .as_str()
            .ok_or("session args must be an array of strings")?;
        let allowed = match arg {
            "--offline" => true,
            "--model" => args.next().and_then(Value::as_str).is_some_and(model),
            _ => arg.strip_prefix("--model=").is_some_and(model),
        };
        if !allowed {
            return Err(format!(
                "remote session args may only be --offline or --model <name>; refused {arg:?}"
            ));
        }
    }
    Ok(())
}
pub(super) fn relay_cwd(cwd: &str) -> Result<(), String> {
    let path = std::path::Path::new(cwd);
    if path.is_absolute() && path.is_dir() {
        Ok(())
    } else {
        Err(format!(
            "remote cwd {cwd:?} must be an existing absolute directory"
        ))
    }
}
pub async fn dispatch(rt: &Runtime, req: &Value) -> Result<Value, String> {
    run(rt, req, false).await
}
/// Herdr operations requested by a relay peer.
pub async fn dispatch_relay(rt: &Runtime, req: &Value) -> Result<Value, String> {
    run(rt, req, true).await
}
async fn run(rt: &Runtime, req: &Value, relay: bool) -> Result<Value, String> {
    let op = str_field(req, "op");
    let machine = str_field(req, "machine");
    let requested = str_field(req, "to");
    let session_target = SessionTarget::parse(requested);
    let qualified = !relay && op != "workspace_close" && session_target.is_qualified();
    let resolved = if relay || requested.is_empty() || op == "workspace_close" {
        None
    } else if qualified {
        Some(resolve_target(rt, session_target, false).await?)
    } else {
        let scope = (!machine.is_empty()).then_some(machine);
        let row = rt.resolve_directory_target(requested, scope).await;
        if requested.contains('@') {
            // A name containing '@' may be in the directory, but is not an
            // offline address. Do not synthesize a row or forward it raw.
            Some(row?)
        } else {
            row.ok()
        }
    };
    let target = resolved
        .as_ref()
        .map_or(requested, |(row, _)| str_field(row, "id"));
    let owner = resolved
        .as_ref()
        .map(|(row, _)| str_field(row, "machine_id"))
        .unwrap_or("");
    if qualified && !machine.is_empty() && machine != owner {
        return Err(format!(
            "target {requested:?} is not on machine {machine:?}"
        ));
    }
    let remote = if machine.is_empty() || qualified {
        owner
    } else {
        machine
    };
    // An identity-checked request (the MCP stop) is judged against this
    // machine's herdr and never relayed: a peer, perhaps on an older version,
    // would not check the expectations, and its row may merely share the
    // target's pane-id string. Asked for another machine explicitly, refuse.
    let checked = !str_field(req, "expect_pane").is_empty()
        || req["expect_ids"]
            .as_array()
            .is_some_and(|ids| !ids.is_empty());
    if checked && !machine.is_empty() && machine != rt.machine {
        return Err(format!(
            "an identity-checked {op} is handled only on this machine; refused for {machine}"
        ));
    }
    if !relay && !checked && !remote.is_empty() && remote != rt.machine {
        if rt.cfg.remote_messages == "refuse" {
            return Err("cross-machine operation refused: remote_messages=refuse".into());
        }
        let mut forwarded = req.clone();
        forwarded["type"] = json!(op);
        forwarded["machine_id"] = json!(remote);
        // The qualifier belongs to this daemon's directory. The host
        // receives a canonical ID and verifies the local pane itself.
        forwarded["session_id"] = json!(target);
        // Stamp the provenance the target checks workspace ownership against;
        // without it every legitimate cross-machine workspace op is refused.
        forwarded["origin_machine"] = json!(rt.machine);
        forwarded["workspace_id"] = if op == "workspace_close" {
            json!(target)
        } else {
            req["workspace"].clone()
        };
        return if qualified || machine.is_empty() {
            let link_id = resolved
                .as_ref()
                .and_then(|(_, link_id)| *link_id)
                .ok_or("remote target has no link provenance")?;
            super::engine::call_on_link(rt, link_id, forwarded).await
        } else {
            super::engine::call_machine(rt, remote, forwarded).await
        };
    }
    require(rt).await?;
    // The origin of a relay operation. `origin_machine` is asserted by the
    // sending daemon over its relay connection and trusted under the same
    // device-level trust model as idle frames: it is not independently
    // authenticated per frame. Workspace ownership is recorded per origin.
    let relay_origin = str_field(req, "origin_machine").to_string();
    let owner_of = |state: &super::State, id: &str| -> Option<String> {
        state
            .relay_workspaces
            .iter()
            .find(|workspace| workspace.id == id)
            .map(|workspace| workspace.origin.clone())
    };
    match op {
        "workspace_list" => {
            let listed = quick("workspace.list", json!({})).await?;
            let panes = panes().await.unwrap_or_default();
            let workspaces = listed["workspaces"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|w| {
                    let id = str_field(w, "workspace_id");
                    let cwd = panes
                        .iter()
                        .find(|p| {
                            str_field(p, "workspace_id") == id && !str_field(p, "cwd").is_empty()
                        })
                        .map(|p| str_field(p, "cwd"))
                        .unwrap_or("");
                    json!({"id":id,"name":w["label"],"cwd":cwd})
                })
                .collect::<Vec<_>>();
            Ok(json!({"workspaces":workspaces}))
        }
        "workspace_create" | "session_create" => {
            let name = str_field(req, "name");
            let cwd = str_field(req, "cwd");
            let agent = str_field(req, "agent");
            if name.is_empty() || cwd.is_empty() {
                return Err("workspace/session add requires --name and --cwd".into());
            }
            // deferred: allow other machines to start agy
            // | impact: remote session/workspace add cannot start agy because its pane cannot
            // be verified as a local agent session | trigger: a native Antigravity adapter
            // registers agy and supports local pane identity checks
            let supported = if relay {
                &["pi", "claude"][..]
            } else {
                &["pi", "claude", "agy"][..]
            };
            if !(supported.contains(&agent) || op == "workspace_create" && agent.is_empty()) {
                return Err(format!("--agent must be {}", supported.join(" or ")));
            }
            if !agent.is_empty() && name.starts_with('-') {
                return Err(
                    "--name must not start with '-': it is the agent's name in Herdr, and a flag to pi and claude"
                        .into(),
                );
            }
            if relay {
                relay_cwd(cwd)?;
                relay_agent_args(&req["args"])?;
            }
            if relay && relay_origin.is_empty() {
                return Err("relay workspace operations require origin_machine provenance".into());
            }
            let workspace = str_field(req, "workspace").to_string();
            if relay && !workspace.is_empty() {
                match owner_of(&rt.state.lock().unwrap(), &workspace) {
                    Some(origin) if origin == relay_origin => {}
                    Some(_) => {
                        return Err(format!(
                            "workspace {workspace} is owned by another relay origin"
                        ))
                    }
                    None => {
                        return Err("relay may add sessions only to workspaces it created".into())
                    }
                }
            }
            let workspace = if op == "session_create" && workspace.is_empty() {
                let listed = panes().await?;
                let state = rt.state.lock().unwrap();
                listed
                    .iter()
                    .filter(|p| {
                        !relay
                            || owner_of(&state, str_field(p, "workspace_id")).as_deref()
                                == Some(relay_origin.as_str())
                    })
                    .find(|p| str_field(p, "cwd") == cwd || str_field(p, "foreground_cwd") == cwd)
                    .map(|p| str_field(p, "workspace_id").to_string())
                    .unwrap_or_default()
            } else {
                workspace
            };
            let result = if workspace.is_empty() {
                quick("workspace.create", json!({"cwd":cwd,"label":name})).await?
            } else {
                quick(
                    "tab.create",
                    json!({"workspace_id":workspace,"cwd":cwd,"label":name}),
                )
                .await?
            };
            let pane = str_field(&result["root_pane"], "pane_id");
            if pane.is_empty() {
                return Err("herdr did not return a pane".into());
            }
            let created = if str_field(&result["root_pane"], "workspace_id").is_empty() {
                str_field(&result["workspace"], "workspace_id")
            } else {
                str_field(&result["root_pane"], "workspace_id")
            };
            if relay && workspace.is_empty() && !created.is_empty() {
                rt.state
                    .lock()
                    .unwrap()
                    .relay_workspaces
                    .insert(super::RelayWorkspace {
                        id: created.to_string(),
                        origin: relay_origin.clone(),
                    });
            }
            let mut out = json!({"pane_id":pane});
            if agent.is_empty() {
                out["session_id"] = json!("");
            } else {
                // A pane whose agent never started is closed again, so a failed
                // add leaves nothing behind; the error names what happened to it.
                // deferred: an `agent.start` that timed out although herdr started the agent,
                // followed by a failed `pane.close` | impact: that agent runs unrecorded, so MCP
                // cannot stop it (the error names its pane), and on the relay path the
                // relay_workspaces entry outlives its workspace | trigger: herdr reports agent
                // start outcomes idempotently, or such leftovers are seen in use
                let (session, name) = match start_agent(rt, req, pane).await {
                    Ok(started) => started,
                    Err(error) => {
                        let failed = format!("agent.start failed in new pane {pane}: {error}");
                        return Err(match quick("pane.close", json!({"pane_id":pane})).await {
                            Ok(_) => format!("{failed}; closed pane {pane}"),
                            Err(close) => format!(
                                "{failed}; closing it failed too ({close}): pane {pane} is left open"
                            ),
                        });
                    }
                };
                out["session_id"] = json!(session);
                out["name"] = json!(name);
            }
            if op == "workspace_create" {
                out["workspaces"] = json!([{ "id":created,"name":name,"cwd":cwd }]);
            }
            Ok(out)
        }
        "workspace_close" => {
            let id = if target.is_empty() {
                str_field(req, "workspace")
            } else {
                target
            };
            if id.is_empty() {
                return Err("workspace id required".into());
            }
            if relay {
                // A relay peer may close only workspaces its own origin
                // created that hold agent panes alone, never one with a shell
                // the user works in.
                if relay_origin.is_empty() {
                    return Err("relay workspace close requires origin_machine provenance".into());
                }
                match owner_of(&rt.state.lock().unwrap(), id) {
                    Some(origin) if origin == relay_origin => {}
                    Some(_) => {
                        return Err(format!("workspace {id} is owned by another relay origin"))
                    }
                    None => return Err("relay may close only workspaces it created".into()),
                }
                let panes = panes().await?;
                let mut members = panes
                    .iter()
                    .filter(|pane| str_field(pane, "workspace_id") == id)
                    .peekable();
                if members.peek().is_none() || members.any(|pane| native_ids(pane).is_empty()) {
                    return Err("relay may close only workspaces of agent panes".into());
                }
            }
            quick("workspace.close", json!({"workspace_id":id})).await?;
            rt.state
                .lock()
                .unwrap()
                .relay_workspaces
                .retain(|workspace| workspace.id != id);
            Ok(json!({}))
        }
        "session_close" => {
            let pane = pane_for(rt, target, relay).await?;
            // A caller that knows the agent's identity (the MCP stop) names
            // the pane and session ids it expects; every destructive step
            // below re-checks them right before acting.
            let expected = str_field(req, "expect_pane");
            if !expected.is_empty() && pane != expected {
                return Err(format!(
                    "session {target} is now in pane {pane}, not {expected}; left it untouched"
                ));
            }
            let ids: Vec<String> = req["expect_ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|id| id.as_str().map(str::to_string))
                .collect();
            // deferred: an identity check for a local `session_close` without expect_ids (the
            // CLI `session rm`, and every local agent session on the client or manager socket,
            // see port.rs) | impact: as on main, targeting a raw pane id or a stale offline row
            // sends ctrl+c/ctrl+d to and closes whatever agent or foreground work that pane
            // holds now; relay peers are not affected, `revalidate_pane` and `pane_after_stop`
            // check their target | trigger: `session rm` records the identity of agents it
            // starts, or local callers can no longer target raw pane ids
            // deferred: identity checks across machines | impact: for a request without
            // expect_ids, a target can resolve in `run`/`pane_for` to another machine's row by
            // an exact id equal to a pane-id string or by a substring name match, and is then
            // forwarded; a peer on an older version would ignore expect_pane/expect_ids. Since
            // `run` never relays an identity-checked request, this no longer applies to the MCP
            // stop | trigger: MCP stops need to reach other machines, or relay frames carry a
            // protocol version the sender can require
            let identified = !ids.is_empty();
            if identified {
                require_ours(&pane, &ids, "nothing was sent").await?;
            }
            // pi does not exit on one ctrl+c (herdr 0.9.5 with pi 1.5.2: still
            // running 3s later) and exits on ctrl+d in about 0.06s, so a pi gets
            // its ctrl+d after a short wait; other agents keep the long one.
            // The identity herdr reports for the agent being stopped, taken
            // before any key, so a stale report of it can be told from another
            // agent afterwards.
            let listed = panes().await.unwrap_or_default();
            let before = listed.iter().find(|p| str_field(p, "pane_id") == pane);
            let stopped = before.map(native_ids).unwrap_or_default();
            let agent = agent_group(&pane).await;
            let first_wait = if before.is_some_and(|p| str_field(p, "agent") == "pi") {
                PI_CTRL_C_WAIT_SECS
            } else {
                CTRL_C_WAIT_SECS
            };
            let _ = quick("agent.send_keys", json!({"target":pane,"keys":["ctrl+c"]})).await;
            let mut done = format!("sent ctrl+c to pane {pane}");
            let mut held = wait_exited(&pane, first_wait, agent).await;
            if held == Foreground::Agent {
                // The user may have reassigned the pane during the wait.
                // Revalidate before every later destructive operation rather
                // than sending ctrl+d or closing a shell/new agent.
                let Some(current) =
                    pane_after_stop(rt, target, relay, &pane, &stopped, false, &done).await?
                else {
                    return Ok(json!({}));
                };
                // Keys go only to an agent herdr identifies as this session.
                // deferred: a foreground-process check on `Ours` before ctrl+d and the close |
                // impact: herdr 0.9.5 keeps reporting an exited pi for 0.06-0.35s and the close
                // waits up to 2s for that report to clear; something the user starts in the
                // pane within that window can be hit by ctrl+d or the close | trigger: such a
                // loss is seen, or herdr reports an agent's exit without lag
                if identified {
                    require_ours(&current, &ids, &done).await?;
                }
                let _ = quick(
                    "agent.send_keys",
                    json!({"target":current,"keys":["ctrl+d"]}),
                )
                .await;
                done.push_str(" and ctrl+d");
                held = wait_exited(&current, 5, agent).await;
            }
            match held {
                Foreground::Other => {
                    return Err(format!(
                        "{done}; the agent left pane {pane}, but something else now runs in its foreground; left it open"
                    ))
                }
                Foreground::Shell => wait_report_cleared(&pane).await,
                Foreground::Agent => {}
            }
            // Worst case for a pi: 3s after ctrl+c, 5s after ctrl+d, then up to
            // 2s while herdr still lists an agent (10s), plus the herdr
            // requests; 17s for other agents. A command that takes the
            // foreground ends the waiting at once.
            if let Some(current) =
                pane_after_stop(rt, target, relay, &pane, &stopped, true, &done).await?
            {
                if identified {
                    require_closable(&current, &ids, &done).await?;
                }
                quick("pane.close", json!({"pane_id":current}))
                    .await
                    .map_err(|e| format!("{done}, then pane.close failed: {e}"))?;
            }
            Ok(json!({}))
        }
        "agent_prompt" | "agent_keys" | "agent_read" | "agent_wait" => {
            let pane = pane_for(rt, target, relay).await?;
            let timeout = req["timeout_ms"].as_u64().unwrap_or(0);
            let duration = Duration::from_millis(timeout.saturating_add(5000).max(60000));
            let (method, params) = match op {
                "agent_prompt" => {
                    let mut p = json!({"target":pane,"text":req["body"]});
                    if req["wait"].as_bool() == Some(true) {
                        let until = if str_field(req, "until").is_empty() {
                            "idle"
                        } else {
                            str_field(req, "until")
                        };
                        p["wait"] = json!({"until":[until]});
                        if timeout > 0 {
                            p["wait"]["timeout_ms"] = json!(timeout);
                        }
                    }
                    ("agent.prompt", p)
                }
                "agent_keys" => {
                    if req["keys"].as_array().is_none_or(|a| a.is_empty()) {
                        return Err("session keys requires at least one key".into());
                    }
                    ("agent.send_keys", json!({"target":pane,"keys":req["keys"]}))
                }
                "agent_read" => {
                    let source = if str_field(req, "source").is_empty() {
                        "recent"
                    } else {
                        str_field(req, "source")
                    };
                    let mut p =
                        json!({"target":pane,"source":source,"format":"text","strip_ansi":true});
                    if req["lines"].as_i64().unwrap_or(0) > 0 {
                        p["lines"] = req["lines"].clone();
                    }
                    ("agent.read", p)
                }
                _ => {
                    let until = str_field(req, "until");
                    if until.is_empty() {
                        return Err("session wait requires --until idle|blocked".into());
                    }
                    let mut p = json!({"target":pane,"until":[until]});
                    if timeout > 0 {
                        p["timeout_ms"] = json!(timeout);
                    }
                    ("agent.wait", p)
                }
            };
            let result = call(method, params, duration).await?;
            Ok(if op == "agent_read" {
                json!({"text":result["read"]["text"]})
            } else {
                json!({})
            })
        }
        _ => Err(format!("unknown Herdr operation {op}")),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// herdr 0.9.5 payloads: an idle zsh lists itself; `sleep 300` and pi
    /// take the foreground group over.
    #[test]
    fn a_pane_is_idle_only_while_its_shell_has_the_terminal() {
        let info = |group: Value, processes: Value| {
            json!({"process_info":{"pane_id":"w5:p1","shell_pid":768189,
                "foreground_process_group_id":group,"foreground_processes":processes}})
        };
        let idle = info(json!(768189), json!([{"pid":768189,"name":"zsh"}]));
        assert_eq!(shell_has_terminal(&idle), Some(true));
        let sleeping = info(json!(768275), json!([{"pid":768275,"name":"sleep"}]));
        assert_eq!(shell_has_terminal(&sleeping), Some(false));
        let pi = info(json!(763192), json!([{"pid":763192,"name":"pi"}]));
        assert_eq!(shell_has_terminal(&pi), Some(false));
        let unknown = json!({"process_info":{"pane_id":"w5:p1","shell_pid":null,
            "foreground_process_group_id":768189,"foreground_processes":[]}});
        assert_eq!(shell_has_terminal(&unknown), None);
    }

    #[tokio::test]
    async fn a_local_operation_takes_a_device_qualified_id() {
        let dir = crate::relay::tests::TempDir::new();
        let rt = crate::intercom::engine::transport_runtime_on(
            crate::intercom::config::Config { state_dir: dir.0.clone(), ..Default::default() },
            crate::clock::Clock::manual_for_test(),
        );
        let device = "ab".repeat(32);
        let link = crate::intercom::link::LinkId::Mesh([1; 32]);
        {
            let mut state = rt.state.lock().unwrap();
            let entry = state.links.insert(link);
            entry.mesh_label = "peer".into();
            entry.mesh_fingerprint = device.clone();
            entry.connection.directory = vec![json!({"id":"pi/far","machine_id":"peer","harness":"pi"})];
        }
        let token = format!("pi/far@{device}");
        let (row, route) = resolve_target(&rt, SessionTarget::parse(&token), false).await.unwrap();
        assert_eq!((str_field(&row, "id"), route), ("pi/far", Some(link)));
        // A relay peer names panes of this machine, never another device.
        assert!(resolve_target(&rt, SessionTarget::parse(&token), true).await.is_err());
    }

    #[tokio::test]
    async fn wedged_herdr_delays_the_directory_overlay_by_at_most_its_budget() {
        let path = PathBuf::from(format!(
            "/tmp/hd-{}.sock",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        ));
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let held = tokio::spawn(async move {
            let mut streams = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                streams.push(stream);
            }
        });
        let mut rows = vec![json!({"id":"pi/a","harness":"pi","herdr_pane_id":"p1"})];
        let before = rows.clone();
        let started = tokio::time::Instant::now();
        overlay_at(&path, "machine", "host", &mut rows).await;
        assert!(
            started.elapsed() < OVERLAY_BUDGET + Duration::from_millis(500),
            "overlay stalled for {:?}",
            started.elapsed()
        );
        assert_eq!(rows, before, "a timed-out Herdr must leave rows untouched");
        held.abort();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn work_mode_validation_and_metadata_file() {
        assert_eq!(validate_work_mode("").unwrap(), None);
        assert_eq!(
            validate_work_mode("orchestrate").unwrap(),
            Some("orchestrate")
        );
        assert_eq!(validate_work_mode("focus").unwrap(), Some("focus"));
        assert!(validate_work_mode("worker").is_err());
        assert!(validate_work_mode("invalid").is_err());

        let dir =
            std::env::temp_dir().join(format!("pi-famulus-wm-{}", uuid::Uuid::new_v4().simple()));
        write_pane_work_mode(&dir, "pane_42", "focus").unwrap();
        let raw = std::fs::read_to_string(dir.join("work-modes").join("pane_42.json")).unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["work_mode"], "focus");
        assert_eq!(v["pane_id"], "pane_42");
        assert!(write_pane_work_mode(&dir, "../escape", "focus").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
