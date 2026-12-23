use super::config::Config;
use serde_json::{json, Value};
use std::ffi::OsStr;
use std::path::PathBuf;

#[derive(usage::Args)]
pub struct Options {
    #[usage(long, global)]
    pub sock: Option<PathBuf>,
    #[usage(long, global)]
    pub state_dir: Option<PathBuf>,
    #[usage(long, global)]
    pub name: Option<String>,
    #[usage(long, global)]
    pub mcp_listen: Option<String>,
    #[usage(long, global)]
    pub mcp_token: Option<String>,
    #[usage(long, global)]
    pub remote_messages: Option<String>,
    #[usage(long, global)]
    pub local_only: bool,
}

impl Options {
    /// No command-line overrides: the shared configuration file only.
    pub fn without_overrides() -> Self {
        Self {
            sock: None,
            state_dir: None,
            name: None,
            mcp_listen: None,
            mcp_token: None,
            remote_messages: None,
            local_only: false,
        }
    }
}

#[derive(usage::Subcommands)]
pub enum Command {
    /// Read command help or the offline topics: exit-codes, herdr, idle.
    Help {
        path: Vec<String>,
    },
    /// Compatibility entry point for an installed service.
    #[usage(hide)]
    Serve,
    /// Reachable local and remote agent sessions.
    Agents {
        query: Option<String>,
        #[usage(long)]
        json: bool,
        #[usage(long)]
        offline: bool,
        #[usage(long)]
        harness: Option<String>,
        #[usage(long)]
        machine: Option<String>,
        #[usage(long)]
        cwd: Option<String>,
    },
    /// Send text, or read it from stdin when omitted or '-'.
    Send {
        to: String,
        message: Vec<String>,
        #[usage(long)]
        reply_to: Option<String>,
    },
    Status {
        #[usage(long)]
        json: bool,
        #[usage(long)]
        machine: Option<String>,
    },
    NotifyIdle {
        to: String,
        #[usage(long = "from")]
        from: Option<String>,
    },
    IdleStatus {
        subscription_id: String,
    },
    Session {
        #[usage(subcommand)]
        action: SessionCommand,
    },
    Workspace {
        #[usage(subcommand)]
        action: WorkspaceCommand,
    },
    Events {
        #[usage(long, default = "0")]
        since: u64,
        #[usage(long)]
        follow: bool,
    },
    Message {
        id: String,
    },
    Codex {
        #[usage(subcommand)]
        action: CodexCommand,
    },
    Service {
        #[usage(subcommand)]
        action: ServiceCommand,
    },
    /// Local mesh identity. Does not open a network port.
    Mesh {
        #[usage(subcommand)]
        action: MeshCommand,
    },
}
#[derive(usage::Subcommands)]
pub enum SessionCommand {
    Registrations {
        #[usage(long)]
        all: bool,
        #[usage(long)]
        json: bool,
    },
    Unpublish {
        ids: Vec<String>,
    },
    Restore {
        ids: Vec<String>,
    },
    #[usage(alias = "ls")]
    List {
        query: Option<String>,
        #[usage(long)]
        json: bool,
        #[usage(long)]
        agent: Option<String>,
        #[usage(long)]
        machine: Option<String>,
    },
    Add {
        #[usage(long)]
        name: String,
        #[usage(long)]
        cwd: String,
        #[usage(long)]
        agent: String,
        #[usage(long)]
        workspace: Option<String>,
        #[usage(long)]
        machine: Option<String>,
        args: Vec<String>,
    },
    Rm {
        id: String,
    },
    Prompt {
        id: String,
        text: Vec<String>,
        #[usage(long)]
        wait: bool,
        #[usage(long)]
        until: Option<String>,
        #[usage(long)]
        timeout: Option<String>,
    },
    Keys {
        id: String,
        keys: Vec<String>,
    },
    Read {
        id: String,
        #[usage(long)]
        lines: Option<u32>,
        #[usage(long)]
        source: Option<String>,
    },
    Wait {
        id: String,
        #[usage(long)]
        until: String,
        #[usage(long)]
        timeout: Option<String>,
    },
}
#[derive(usage::Subcommands)]
pub enum WorkspaceCommand {
    #[usage(alias = "ls")]
    List {
        #[usage(long)]
        json: bool,
        #[usage(long)]
        machine: Option<String>,
    },
    Add {
        #[usage(long)]
        name: String,
        #[usage(long)]
        cwd: String,
        #[usage(long)]
        agent: Option<String>,
        #[usage(long)]
        machine: Option<String>,
        args: Vec<String>,
    },
    Rm {
        id: String,
        #[usage(long)]
        machine: Option<String>,
    },
}
#[derive(usage::Subcommands)]
pub enum CodexCommand {
    Hook,
    Setup {
        #[usage(long)]
        force: bool,
    },
}
#[derive(usage::Subcommands)]
pub enum ServiceCommand {
    Print,
    Install,
    Uninstall,
    Start,
    Stop,
    Restart,
    Status,
    Logs {
        #[usage(long)]
        follow: bool,
    },
}

#[derive(usage::Subcommands)]
pub enum MeshPeersCommand {
    /// List configured and recorded mesh peer addresses.
    #[usage(alias = "list")]
    Ls {
        #[usage(long)]
        json: bool,
    },
    /// Add a peer address (`host:port`) to config and hot-reload.
    Add { addr: String },
    /// Remove a peer address from config and peer book, then hot-reload.
    Rm { addr: String },
}

#[derive(usage::Subcommands)]
pub enum MeshCommand {
    /// Create a mesh root on this machine (alias: `create`).
    #[usage(alias = "create")]
    Init {
        #[usage(long)]
        name: Option<String>,
    },
    /// Print a one-time invite token (root only). The token is a secret.
    Invite {
        #[usage(long)]
        ttl: Option<String>,
        #[usage(long)]
        json: bool,
    },
    /// Redeem an invite. Passing the token as an argument stores it in shell history; use '-' to read stdin.
    Join {
        token: String,
        #[usage(long)]
        name: Option<String>,
    },
    /// Show local mesh identity, live peer states, recorded IPs, and relay status.
    Status {
        #[usage(long)]
        json: bool,
    },
    /// Export the mesh root public key (`pi-mesh-root-pub-v1...`, hex, or DER).
    Pubkey {
        #[usage(long, default = "text")]
        format: String,
        #[usage(long)]
        out: Option<PathBuf>,
    },
    /// List, add, or remove configured/recorded mesh peers.
    Peers {
        #[usage(subcommand)]
        action: MeshPeersCommand,
    },
    /// Force an immediate reconnect attempt on mesh peers and relay.
    Reconnect,
    /// Configure or inspect the client's relay connection.
    Relay {
        #[usage(subcommand)]
        action: MeshRelayCommand,
    },
    /// Write a root backup. Never writes into the identity directory.
    ExportRoot {
        path: String,
        #[usage(long = "passphrase-file")]
        passphrase_file: Option<PathBuf>,
        #[usage(long = "demote")]
        demote: bool,
    },
    /// Restore a root backup.
    ImportRoot {
        path: String,
        #[usage(long = "passphrase-file")]
        passphrase_file: Option<PathBuf>,
    },
    /// Transfer mesh root authority to a connected member device (root only).
    TransferRoot { peer: String },
    /// Demote this machine from mesh root to an ordinary member.
    DemoteRoot {
        #[usage(long = "yes")]
        yes: bool,
    },
    /// Revoke a device (name or fingerprint) or an invite id (root only).
    /// Other members may accept that device until its credential expires (7 days by default).
    Revoke {
        device: Option<String>,
        #[usage(long)]
        invite: Option<String>,
    },
    /// Remove local mesh membership.
    Leave {
        #[usage(long)]
        yes: bool,
        #[usage(long = "forget-root")]
        forget_root: bool,
        #[usage(long)]
        force: bool,
    },
}

#[derive(usage::Subcommands)]
pub enum MeshRelayCommand {
    /// Set relay URL (auto-completes scheme and path) and SPKI pin, then hot-reload.
    Set {
        url: String,
        #[usage(long)]
        pin: String,
        #[usage(long)]
        transport: Option<String>,
        #[usage(long = "ohttp-relay")]
        ohttp_relay: Option<String>,
        #[usage(long = "ohttp-gateway")]
        ohttp_gateway: Option<String>,
        #[usage(long = "ohttp-streaming")]
        ohttp_streaming: Option<String>,
    },
    /// Remove relay configuration and hot-reload.
    Clear,
    /// Show configured relay status.
    Status {
        #[usage(long)]
        json: bool,
    },
}

pub async fn run_mesh_cli(home: PathBuf, action: MeshCommand) -> Result<(), String> {
    let cfg = Config::load(&home, &Options::without_overrides())?;
    run_mesh(&home, &cfg, action).await
}

async fn run_mesh(home: &std::path::Path, cfg: &Config, action: MeshCommand) -> Result<(), String> {
    let now_ms = crate::proto::now_ms();
    let mut should_reload = false;
    let output = match action {
        MeshCommand::Init { name } => {
            should_reload = true;
            super::mesh::commands::create(cfg, name.as_deref(), now_ms)?
        }
        MeshCommand::Invite { ttl, json } => {
            super::mesh::commands::invite(cfg, ttl.as_deref(), json, now_ms)?
        }
        MeshCommand::Join { token, name } => {
            should_reload = true;
            super::mesh::commands::join_with_home(Some(home), cfg, &token, name.as_deref(), now_ms)?
        }
        MeshCommand::Status { json } => {
            let net = if let Ok(mut conn) =
                crate::client::connect_existing(home, &crate::client::HelloMode::Cli).await
            {
                conn.roundtrip::<crate::proto::NetworkStatusOk>(
                    crate::proto::RequestKind::NetworkStatus,
                )
                .await
                .unwrap_or_else(|_| super::offline_network_status(home, ""))
            } else {
                super::offline_network_status(home, "")
            };
            let text = if json {
                serde_json::to_string_pretty(&net).map_err(|e| e.to_string())?
            } else {
                format_network_status(&net)
            };
            super::mesh::commands::CommandOutput {
                stdout: text,
                stderr: String::new(),
                secret: false,
            }
        }
        MeshCommand::Pubkey { format, out } => {
            super::mesh::commands::pubkey(cfg, &format, out.as_deref())?
        }
        MeshCommand::Peers { action } => match action {
            MeshPeersCommand::Ls { json } => super::mesh::commands::peers_ls(cfg, json)?,
            MeshPeersCommand::Add { addr } => {
                should_reload = true;
                super::mesh::commands::peers_add(home, &addr)?
            }
            MeshPeersCommand::Rm { addr } => {
                should_reload = true;
                super::mesh::commands::peers_rm(home, cfg, &addr)?
            }
        },
        MeshCommand::Reconnect => {
            let reply = super::localrpc::call_raw(cfg, json!({"op":"mesh_reconnect"}))
                .await
                .map_err(|e| {
                    if no_daemon(&e) {
                        "pi-famulus daemon is not running; start it with 'pi-famulus serve'".into()
                    } else {
                        e
                    }
                })?;
            if !text(&reply, "error").is_empty() {
                return Err(text(&reply, "error").into());
            }
            super::mesh::commands::CommandOutput {
                stdout: "reconnect triggered".into(),
                stderr: String::new(),
                secret: false,
            }
        }
        MeshCommand::Relay { action } => match action {
            MeshRelayCommand::Set {
                url,
                pin,
                transport,
                ohttp_relay,
                ohttp_gateway,
                ohttp_streaming,
            } => {
                should_reload = true;
                super::mesh::commands::relay_set(
                    home,
                    &url,
                    &pin,
                    transport.as_deref(),
                    ohttp_relay.as_deref(),
                    ohttp_gateway.as_deref(),
                    ohttp_streaming.as_deref(),
                )?
            }
            MeshRelayCommand::Clear => {
                should_reload = true;
                super::mesh::commands::relay_clear(home)?
            }
            MeshRelayCommand::Status { json } => {
                let text = match &cfg.relay {
                    Some(super::config::RelaySection::Valid(r)) => {
                        if json {
                            json!({"configured": true, "url": r.url(), "pin": r.key()}).to_string()
                        } else {
                            format!("relay {}\npin   {}", r.url(), r.key())
                        }
                    }
                    Some(super::config::RelaySection::Invalid(_)) => {
                        if json {
                            json!({"configured": true, "valid": false}).to_string()
                        } else {
                            "relay invalid (use 'pi-famulus mesh relay set <url> --pin <hex>')"
                                .into()
                        }
                    }
                    None => {
                        if json {
                            json!({"configured": false}).to_string()
                        } else {
                            "relay not configured".into()
                        }
                    }
                };
                super::mesh::commands::CommandOutput {
                    stdout: text,
                    stderr: String::new(),
                    secret: false,
                }
            }
        },
        MeshCommand::ExportRoot {
            path,
            passphrase_file,
            demote,
        } => {
            should_reload = demote;
            let passphrase = super::mesh::commands::read_passphrase(passphrase_file.as_deref())?;
            super::mesh::commands::export_root(cfg, &path, &passphrase, demote, now_ms)?
        }
        MeshCommand::ImportRoot {
            path,
            passphrase_file,
        } => {
            should_reload = true;
            super::mesh::commands::guard_import_sources(&path, passphrase_file.is_some())?;
            let passphrase = super::mesh::commands::read_passphrase(passphrase_file.as_deref())?;
            super::mesh::commands::import_root(cfg, &path, &passphrase, now_ms)?
        }
        MeshCommand::TransferRoot { peer } => {
            let mut conn = crate::client::connect_existing(home, &crate::client::HelloMode::Cli)
                .await
                .map_err(|_| {
                    "pi-famulus daemon is not running; start it with 'pi-famulus serve' (offline fallback: use 'export-root', 'import-root', and 'demote-root')"
                        .to_string()
                })?;
            let ok = conn
                .roundtrip::<crate::proto::MeshTransferRootOk>(
                    crate::proto::RequestKind::MeshTransferRoot { target: peer },
                )
                .await?;
            super::mesh::commands::CommandOutput {
                stdout: format!(
                    "transferred mesh root to {} ({})",
                    ok.target_name, ok.target_fingerprint
                ),
                stderr: String::new(),
                secret: false,
            }
        }
        MeshCommand::DemoteRoot { yes } => {
            should_reload = true;
            super::mesh::commands::demote_root(cfg, yes, now_ms)?
        }
        MeshCommand::Revoke { device, invite } => {
            super::mesh::commands::revoke(cfg, device.as_deref(), invite.as_deref())?
        }
        MeshCommand::Leave {
            yes,
            forget_root,
            force,
        } => {
            should_reload = true;
            super::mesh::commands::leave(cfg, yes, forget_root, force)?
        }
    };
    if should_reload {
        let _ = crate::client::reload_messaging(home).await;
    }
    if !output.stderr.is_empty() {
        eprintln!("{}", output.stderr);
    }
    if output.stdout.ends_with('\n') {
        crate::out::bytes(output.stdout.as_bytes());
    } else {
        crate::out::line(&output.stdout);
    }
    Ok(())
}

fn format_rtt_ms(ms: u64) -> String {
    if ms == 0 {
        "<1ms".to_string()
    } else {
        format!("{ms}ms")
    }
}

fn format_network_status(net: &crate::proto::NetworkStatusOk) -> String {
    let mut lines = Vec::new();
    if !net.error.is_empty() {
        lines.push(format!("bridge err: {}", net.error));
    }
    if let Some(m) = &net.mesh {
        let id_line = match m.state.as_str() {
            "active" | "ready" | "error" if !m.device_fp.is_empty() => {
                let role = if m.is_root { "root" } else { "member" };
                let fp = &m.device_fp[..m.device_fp.len().min(12)];
                let exp = m
                    .credential_not_after_ms
                    .map(|ts| {
                        let now = crate::proto::now_ms();
                        if ts <= now {
                            "EXPIRED".to_string()
                        } else {
                            format!("expires in {}", crate::fmt::human_duration(ts - now))
                        }
                    })
                    .unwrap_or_default();
                format!("{} ({role}, fp={fp}, {exp})", net.name)
            }
            other => other.to_string(),
        };
        lines.push(format!("identity: {id_line}"));
        lines.push(format!(
            "mesh:     {} (listen: {}, lan-discovery: {})",
            m.state,
            if m.listen.is_empty() { "-" } else { &m.listen },
            if m.lan_discovery.is_empty() {
                "off"
            } else {
                &m.lan_discovery
            }
        ));
        if !m.advertised_addrs.is_empty() {
            lines.push(format!("addrs:    {}", m.advertised_addrs.join(", ")));
        }
        if !m.reason.is_empty() {
            lines.push(format!("mesh err: {}", m.reason));
        }
    } else {
        lines.push(format!("mesh:     {}", net.state));
    }
    if let Some(r) = &net.relay {
        let pin = if r.pin.is_empty() {
            "-"
        } else {
            &r.pin[..r.pin.len().min(12)]
        };
        let kx = if r.tls_kx.is_empty() {
            String::new()
        } else {
            format!(", kx: {}", r.tls_kx)
        };
        let rtt = r
            .rtt_ms
            .map(|ms| format!(", rtt: {}", format_rtt_ms(ms)))
            .unwrap_or_default();
        lines.push(format!(
            "relay:    {} (url: {}, pin: {}{kx}{rtt})",
            r.state,
            if r.url.is_empty() { "-" } else { &r.url },
            pin
        ));
        if !r.reason.is_empty() {
            lines.push(format!("relay err: {}", r.reason));
        }
    } else {
        lines.push("relay:    off (not configured)".to_string());
    }
    if net.peers.is_empty() {
        lines.push("peers:    (none)".to_string());
    } else {
        lines.push(format!("peers:    {}", net.peers.len()));
        for p in &net.peers {
            let name = if p.name.is_empty() { "-" } else { &p.name };
            let addr = if p.address.is_empty() {
                "-"
            } else {
                &p.address
            };
            let kx = if p.tls_kx.is_empty() {
                String::new()
            } else {
                format!("  kx={}", p.tls_kx)
            };
            let rtt = p
                .rtt_ms
                .map(|ms| format!("  rtt={}", format_rtt_ms(ms)))
                .unwrap_or_default();
            let err = if p.reason.is_empty() {
                String::new()
            } else {
                format!("  err={}", p.reason)
            };
            lines.push(format!(
                "  {name:<16}  {:<12}  {addr}{kx}{rtt}{err}",
                p.state
            ));
        }
    }
    if !net.remote_sessions.is_empty() {
        lines.push(format!(
            "remote:   {} session(s)",
            net.remote_sessions.len()
        ));
    }
    lines.join("\n")
}

pub async fn run_command(home: PathBuf, action: Command) -> Result<(), String> {
    run(home, Options::without_overrides(), action).await
}

pub async fn run(home: PathBuf, options: Options, action: Command) -> Result<(), String> {
    if let Command::Help { path } = &action {
        crate::out::bytes(help_text(path)?.as_bytes());
        return Ok(());
    }
    if matches!(action, Command::Serve) {
        return crate::client::cmd_serve(&home).await;
    }
    let cfg = Config::load(&home, &options)?;
    if matches!(&action, Command::Mesh { .. }) {
        let Command::Mesh { action } = action else {
            unreachable!("matched mesh")
        };
        return run_mesh(&home, &cfg, action).await;
    }
    // Every command that takes `--machine` names its machine the same way.
    let mut action = action;
    let agents = matches!(action, Command::Agents { .. });
    let mut listing = Value::Null;
    let mut machines = Machines::default();
    if let Some(machine) = machine_arg(&mut action) {
        let named = machine.clone().filter(|name| !name.is_empty());
        if agents || named.is_some() {
            listing = list_sessions(&cfg, true).await?;
            machines = Machines::from_listing(&listing);
        }
        if let Some(name) = named {
            *machine = Some(machines.resolve(&name)?);
        }
    }
    let (as_json, collection) = match &action {
        Command::Status { json, .. } => (*json, "report"),
        Command::Session {
            action: SessionCommand::Registrations { json, .. },
        } => (*json, "sessions"),
        Command::Session {
            action: SessionCommand::List { json, .. },
        } => (*json, "sessions"),
        Command::Workspace {
            action: WorkspaceCommand::List { json, .. },
        } => (*json, "workspaces"),
        _ => (false, ""),
    };
    let pane_filter = match &action {
        Command::Session {
            action:
                SessionCommand::List {
                    query,
                    agent,
                    machine,
                    ..
                },
        } => Some((query.clone(), agent.clone(), machine.clone())),
        _ => None,
    };
    let req = match action {
        Command::Agents {
            query,
            json: as_json,
            offline,
            harness,
            machine,
            cwd,
        } => {
            let rows: Vec<Value> = listing["sessions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|s| {
                    !s["all"].as_bool().unwrap_or(false)
                        && (offline
                            || !matches!(s["status"].as_str(), Some("offline" | "notLoaded")))
                        && session_matches(
                            s,
                            query.as_deref(),
                            harness.as_deref(),
                            machine.as_deref(),
                            &machines,
                            cwd.as_deref(),
                        )
                })
                .cloned()
                .collect();
            if as_json {
                print_json(&json!(rows));
            } else {
                for s in rows {
                    crate::out::line(&format!(
                        "{}\t{}\t{}\t{}\t{}",
                        text(&s, "id"),
                        text(&s, "name"),
                        text(&s, "status"),
                        machines.label_of(&s),
                        text(&s, "cwd")
                    ));
                }
            }
            return Ok(());
        }
        Command::Send {
            to,
            message,
            reply_to,
        } => {
            let reply_to = reply_to.filter(|value| !value.is_empty());
            let body = if message.is_empty() || message == ["-"] {
                use std::io::Read;
                let mut s = String::new();
                std::io::stdin()
                    .read_to_string(&mut s)
                    .map_err(|e| e.to_string())?;
                s
            } else {
                message.join(" ")
            };
            let reply = reply_to.or_else(|| codex_reply_to(std::env::var("CODEX_THREAD_ID").ok()));
            let to = resolve_target(&cfg, &to).await?;
            json!({"op":"send","to":to,"body":body,"reply_to":reply})
        }
        Command::Status { json: _, machine } => json!({"op":"status","machine":machine}),
        Command::NotifyIdle { to, from } => {
            let from = idle_watcher(from, std::env::var("CODEX_THREAD_ID").ok())?;
            json!({"op":"subscribe_idle","to":to,"as":from})
        }
        Command::IdleStatus { subscription_id } => {
            json!({"op":"idle_status","subscription_id":subscription_id})
        }
        Command::Session { action } => match action {
            SessionCommand::Registrations { all, .. } => {
                json!({"op":"session_registrations","all":all})
            }
            SessionCommand::Unpublish { ids } => json!({"op":"session_unpublish","args":ids}),
            SessionCommand::Restore { ids } => json!({"op":"session_restore","args":ids}),
            SessionCommand::List { machine, .. } => {
                json!({"op":"list","all":true,"machine":machine})
            }
            SessionCommand::Add {
                name,
                cwd,
                agent,
                workspace,
                machine,
                args,
            } => {
                json!({"op":"session_create","name":name,"cwd":cwd,"agent":agent,"workspace":workspace,"machine":machine,"args":args})
            }
            SessionCommand::Rm { id } => json!({"op":"session_close","to":id}),
            SessionCommand::Prompt {
                id,
                text,
                wait,
                until,
                timeout,
            } => {
                json!({"op":"agent_prompt","to":id,"body":text.join(" "),"wait":wait || until.is_some(),"until":until,"timeout_ms":timeout_ms(timeout)?})
            }
            SessionCommand::Keys { id, keys } => json!({"op":"agent_keys","to":id,"keys":keys}),
            SessionCommand::Read { id, lines, source } => {
                json!({"op":"agent_read","to":id,"lines":lines,"source":source})
            }
            SessionCommand::Wait { id, until, timeout } => {
                json!({"op":"agent_wait","to":id,"until":until,"timeout_ms":timeout_ms(timeout)?})
            }
        },
        Command::Workspace { action } => match action {
            WorkspaceCommand::List { machine, .. } => {
                json!({"op":"workspace_list","machine":machine})
            }
            WorkspaceCommand::Add {
                name,
                cwd,
                agent,
                machine,
                args,
            } => {
                json!({"op":"workspace_create","name":name,"cwd":cwd,"agent":agent,"machine":machine,"args":args})
            }
            WorkspaceCommand::Rm { id, machine } => {
                json!({"op":"workspace_close","to":id,"machine":machine})
            }
        },
        Command::Events { since, follow } => {
            return super::http::inspect_events(&cfg, since, follow).await
        }
        Command::Message { id } => return super::http::inspect_message(&cfg, &id).await,
        Command::Codex { action } => return super::native::codex_helper(action).await,
        Command::Service { action } => {
            return super::service::run(&home, &cfg, &options, action).await
        }
        Command::Help { .. } | Command::Serve | Command::Mesh { .. } => unreachable!(),
    };
    let op = text(&req, "op").to_string();
    let r = match super::localrpc::call_raw(&cfg, req.clone()).await {
        Ok(reply) => {
            if !text(&reply, "error").is_empty() {
                if op == "send"
                    && text(&reply, "status") == "unknown"
                    && !text(&reply, "message_id").is_empty()
                {
                    crate::out::line(&format!(
                        "{} {}",
                        text(&reply, "message_id"),
                        text(&reply, "status")
                    ));
                }
                return Err(text(&reply, "error").into());
            }
            reply
        }
        Err(error) if op == "status" && text(&req, "machine").is_empty() && no_daemon(&error) => {
            let mut report = super::tool_status_report().await;
            let name = if cfg.name.is_empty() {
                std::env::var("USER").unwrap_or_else(|_| "user".into())
            } else {
                cfg.name.clone()
            };
            report["machine"] = json!(format!("{name}@{}", super::config::hostname()));
            report["daemon"] = json!("not running");
            report["socket"] = json!(cfg.sock);
            report["mcp_listen"] = json!(cfg.mcp_listen);
            json!({"report":report})
        }
        Err(error) => return Err(error),
    };
    if op == "send" {
        if !text(&r, "message_id").is_empty() || !text(&r, "status").is_empty() {
            let mut line = format!("{} {}", text(&r, "message_id"), text(&r, "status"));
            let last_hop = text(&r, "last_hop");
            if !last_hop.is_empty() {
                line.push_str(&format!(" last_hop={last_hop}"));
            }
            crate::out::line(&line);
        } else {
            crate::out::line("ok");
        }
        if text(&req, "reply_to").is_empty() {
            eprintln!("note: no reply identity (--reply-to <session-id>); the recipient cannot reply to this message");
        }
        return Ok(());
    }
    if matches!(op.as_str(), "subscribe_idle" | "idle_status") {
        let mut line = format!("{} {}", text(&r, "subscription_id"), text(&r, "status"));
        if !text(&r, "delivery_mode").is_empty() {
            line.push(' ');
            line.push_str(text(&r, "delivery_mode"));
        }
        crate::out::line(&line);
        return Ok(());
    }
    if matches!(op.as_str(), "session_create" | "workspace_create") {
        let key = if op == "session_create" {
            "session"
        } else {
            "workspace"
        };
        if let Some(id) = r[key]["id"].as_str() {
            crate::out::line(id);
            return Ok(());
        }
    }
    if matches!(
        op.as_str(),
        "session_close"
            | "workspace_close"
            | "agent_prompt"
            | "agent_keys"
            | "agent_wait"
            | "session_unpublish"
            | "session_restore"
    ) {
        crate::out::line("ok");
        return Ok(());
    }
    let mut v = if collection.is_empty() {
        r
    } else {
        r[collection].clone()
    };
    if let (Some((query, agent, machine)), Some(rows)) = (pane_filter, v.as_array_mut()) {
        rows.retain(|row| {
            !text(row, "herdr_pane_id").is_empty()
                && session_matches(
                    row,
                    query.as_deref(),
                    agent.as_deref(),
                    machine.as_deref(),
                    &machines,
                    None,
                )
        });
    }
    if collection == "report" && !as_json {
        for tool in ["claude", "pi", "codex", "herdr"] {
            if text(&v, tool).is_empty() {
                v[tool] = json!("not installed");
            }
        }
    }
    if let Some(s) = v.get("text").and_then(Value::as_str) {
        crate::out::bytes(s.as_bytes());
    } else if as_json {
        print_json(&v);
    } else if let Some(rows) = v.as_array() {
        for row in rows {
            crate::out::line(&format!(
                "{}\t{}\t{}",
                text(row, "id"),
                text(row, "name"),
                text(row, "status")
            ));
        }
    } else if let Some(fields) = v.as_object() {
        for (key, value) in fields {
            crate::out::line(&format!(
                "{key}\t{}",
                value
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| value.to_string())
            ));
        }
    }
    Ok(())
}
fn no_daemon(error: &str) -> bool {
    error.starts_with("client daemon is not running (")
}

async fn list_sessions(cfg: &Config, all: bool) -> Result<Value, String> {
    let reply =
        super::localrpc::call_raw(cfg, json!({"op":"list","all":all,"machines":true})).await?;
    if !text(&reply, "error").is_empty() {
        return Err(text(&reply, "error").into());
    }
    Ok(reply)
}

async fn resolve_target(cfg: &Config, target: &str) -> Result<String, String> {
    let reply = match list_sessions(cfg, false).await {
        Ok(reply) => reply,
        Err(_) => return Ok(target.into()),
    };
    let rows: Vec<&Value> = reply["sessions"].as_array().into_iter().flatten().collect();
    if rows.iter().any(|row| text(row, "id") == target) {
        return Ok(target.into());
    }
    let hits: Vec<&str> = rows
        .iter()
        .filter(|row| !super::plaintext_target(row) && text(row, "name") == target)
        .map(|row| text(row, "id"))
        .collect();
    match hits.as_slice() {
        [] => Ok(target.into()),
        [id] => Ok((*id).into()),
        _ => Err(format!("ambiguous target {target:?}: {}", hits.join(", "))),
    }
}

fn idle_watcher(explicit: Option<String>, codex: Option<String>) -> Result<String, String> {
    let from = explicit
        .or_else(|| codex_reply_to(codex))
        .unwrap_or_default();
    let from = from.trim();
    if from.is_empty() {
        Err("--from is required: pass your intercom session id (or set CODEX_THREAD_ID)".into())
    } else {
        Ok(from.into())
    }
}

fn session_matches(
    row: &Value,
    query: Option<&str>,
    harness: Option<&str>,
    machine: Option<&str>,
    machines: &Machines,
    cwd: Option<&str>,
) -> bool {
    query.is_none_or(|query| {
        query.is_empty()
            || ["id", "name", "machine_id", "machine_name", "cwd"]
                .iter()
                .any(|key| {
                    text(row, key)
                        .to_lowercase()
                        .contains(&query.to_lowercase())
                })
    }) && harness.is_none_or(|harness| {
        harness.is_empty() || text(row, "harness").eq_ignore_ascii_case(harness)
    }) && machine.is_none_or(|machine| machine.is_empty() || machines.owns(row, machine))
        && cwd.is_none_or(|cwd| text(row, "cwd").starts_with(cwd))
}

/// The `--machine` argument of the commands that take one.
fn machine_arg(action: &mut Command) -> Option<&mut Option<String>> {
    match action {
        Command::Agents { machine, .. }
        | Command::Status { machine, .. }
        | Command::Session {
            action: SessionCommand::List { machine, .. } | SessionCommand::Add { machine, .. },
        }
        | Command::Workspace {
            action:
                WorkspaceCommand::List { machine, .. }
                | WorkspaceCommand::Add { machine, .. }
                | WorkspaceCommand::Rm { machine, .. },
        } => Some(machine),
        _ => None,
    }
}

/// The machine `arg` names among `known` labels: the label spelled exactly
/// so, else the only one that matches once case and one trailing `.local`
/// are ignored on both sides. Devices that share a name are labelled
/// `name#<start of fingerprint>`; failing the above, `arg` is such a name.
fn resolve_machine(arg: &str, known: &[String]) -> Result<String, String> {
    if known.iter().any(|label| label == arg) {
        return Ok(arg.into());
    }
    let fold = |name: &str| {
        let name = name.to_lowercase();
        name.strip_suffix(".local").map(str::to_string).unwrap_or(name)
    };
    let mut labels: Vec<&str> = known.iter().map(String::as_str).collect();
    labels.sort_by_key(|label| (label.to_lowercase(), *label));
    labels.dedup();
    let wanted = fold(arg);
    let mut hits: Vec<&str> = labels.iter().copied().filter(|label| fold(label) == wanted).collect();
    if hits.is_empty() {
        let shares = |label: &str| label.split_once('#').is_some_and(|(name, _)| fold(name) == wanted);
        hits = labels.iter().copied().filter(|label| shares(label)).collect();
    }
    match hits.as_slice() {
        [label] => Ok((*label).into()),
        [] => Err(format!("no machine named '{arg}'; known machines: {}", labels.join(", "))),
        _ => Err(format!("machine '{arg}' is ambiguous; candidates: {}", hits.join(", "))),
    }
}

/// The machines `--machine` can name, from the daemon's session listing:
/// this machine, the mesh peers the daemon can route to (with or without
/// sessions) and the owner of every listed session.
#[derive(Default)]
struct Machines {
    /// False for a daemon that predates the listing: names pass unchanged.
    listed: bool,
    /// This machine's identity, as session rows and the daemon spell it.
    local: String,
    /// This machine's device label in its mesh; empty outside one.
    label: String,
    /// The labels of the other machines, as the machine column shows them.
    remote: Vec<String>,
    /// The device fingerprint and the label of each mesh peer.
    peers: Vec<(String, String)>,
    /// Exact spellings the labels do not show, each with the machine it
    /// stands for: this machine's identity and the name half of it, and the
    /// owner of a listed session as its row spells it.
    aliases: Vec<(String, String)>,
}

impl Machines {
    fn from_listing(reply: &Value) -> Self {
        let Some(info) = reply.get("machines") else {
            return Self::default();
        };
        let (local, label) = (text(info, "local").to_string(), text(info, "label").to_string());
        let mut known = Self { listed: true, local, label, ..Self::default() };
        known.aliases.push((known.local.clone(), known.local.clone()));
        if let Some((name, _)) = known.local.split_once('@') {
            known.aliases.push((name.into(), known.local.clone()));
        }
        for peer in info["peers"].as_array().into_iter().flatten() {
            known.remote.push(text(peer, "label").into());
            known.peers.push((text(peer, "fingerprint").into(), text(peer, "label").into()));
        }
        for row in reply["sessions"].as_array().into_iter().flatten() {
            let owner = text(row, "machine_id");
            if !owner.is_empty() && owner != known.local {
                let shown = [known.owner_label(owner), text(row, "machine_name")].map(String::from);
                known.remote.extend(shown);
                known.aliases.push((owner.into(), owner.into()));
            }
        }
        known.remote.retain(|label| !label.is_empty());
        known.remote.sort();
        known.remote.dedup();
        known
    }

    /// What to filter by or send to the daemon for `--machine <arg>`: a
    /// machine's label, or this machine's identity.
    fn resolve(&self, arg: &str) -> Result<String, String> {
        if !self.listed {
            return Ok(arg.into());
        }
        let labelled = |name: &str| self.remote.iter().any(|label| label == name);
        let hit = match self.peers.iter().chain(&self.aliases).find(|(alias, _)| alias == arg) {
            Some((_, machine)) if !labelled(arg) => machine.clone(),
            _ => {
                let own = if self.label.is_empty() { &self.local } else { &self.label };
                let mut known = self.remote.clone();
                known.push(own.clone());
                resolve_machine(arg, &known)?
            }
        };
        // This machine's label means this machine, unless a peer has it too.
        Ok(if hit == self.label && !labelled(&hit) { self.local.clone() } else { hit })
    }

    /// How the owner of a remote session is shown when its row has no
    /// machine name. A relayed session is owned by a device fingerprint: a
    /// mesh peer's shows that peer's label, any other its first 12 digits.
    fn owner_label<'a>(&'a self, owner: &'a str) -> &'a str {
        match self.peers.iter().find(|(fingerprint, _)| fingerprint == owner) {
            Some((_, label)) => label,
            None if crate::relay::manifest::fingerprint(owner) => &owner[..12],
            None => owner,
        }
    }

    /// Whether a session row belongs to `machine`, a name `resolve` gave.
    fn owns(&self, row: &Value, machine: &str) -> bool {
        let owner = text(row, "machine_id");
        // A session registered on this machine carries no owner.
        (owner.is_empty() && machine == self.local)
            || owner == machine
            || text(row, "machine_name") == machine
            || owner.starts_with(&format!("{machine}@"))
            // A relayed session goes by the label shown for its device.
            || self.owner_label(owner) == machine
    }

    /// The MACHINE column of a session row.
    fn label_of<'a>(&'a self, row: &'a Value) -> &'a str {
        let owner = text(row, "machine_id");
        let names = if owner.is_empty() || owner == self.local {
            [self.label.as_str(), "-"]
        } else {
            [text(row, "machine_name"), self.owner_label(owner)]
        };
        names.into_iter().find(|name| !name.is_empty()).unwrap_or("-")
    }
}

fn codex_reply_to(id: Option<String>) -> Option<String> {
    let id = id?;
    let id = id.trim();
    if id.is_empty() {
        None
    } else if id.starts_with("codex/") {
        Some(id.into())
    } else {
        Some(format!("codex/{id}"))
    }
}

fn timeout_ms(value: Option<String>) -> Result<i64, String> {
    let Some(value) = value else { return Ok(0) };
    let invalid = || format!("invalid duration {value:?}");
    let (negative, mut rest) = if let Some(rest) = value.strip_prefix('-') {
        (true, rest)
    } else {
        (false, value.strip_prefix('+').unwrap_or(&value))
    };
    if rest == "0" {
        return Ok(0);
    }
    if rest.is_empty() {
        return Err(invalid());
    }
    let limit = if negative {
        1_u128 << 63
    } else {
        i64::MAX as u128
    };
    let mut nanos = 0_u128;
    while !rest.is_empty() {
        let integer_end = rest.bytes().take_while(u8::is_ascii_digit).count();
        let whole = if integer_end == 0 {
            0
        } else {
            rest[..integer_end].parse::<u64>().map_err(|_| invalid())?
        };
        rest = &rest[integer_end..];
        let mut fraction = 0_u64;
        let mut scale = 1_f64;
        let mut fraction_digits = 0;
        if let Some(after_dot) = rest.strip_prefix('.') {
            fraction_digits = after_dot.bytes().take_while(u8::is_ascii_digit).count();
            let mut precision_lost = false;
            for digit in after_dot[..fraction_digits].bytes() {
                if precision_lost {
                    continue;
                }
                if fraction > (i64::MAX as u64) / 10 {
                    precision_lost = true;
                    continue;
                }
                let next = fraction * 10 + u64::from(digit - b'0');
                if next > 1_u64 << 63 {
                    precision_lost = true;
                    continue;
                }
                fraction = next;
                scale *= 10.0;
            }
            rest = &after_dot[fraction_digits..];
        }
        if integer_end == 0 && fraction_digits == 0 {
            return Err(invalid());
        }
        let (unit, multiplier) = [
            ("ns", 1_u64),
            ("us", 1_000),
            ("µs", 1_000),
            ("μs", 1_000),
            ("ms", 1_000_000),
            ("s", 1_000_000_000),
            ("m", 60_000_000_000),
            ("h", 3_600_000_000_000),
        ]
        .into_iter()
        .find(|(unit, _)| rest.starts_with(*unit))
        .ok_or_else(invalid)?;
        let fractional_nanos = (fraction as f64 * (multiplier as f64 / scale)) as u128;
        nanos += u128::from(whole) * u128::from(multiplier) + fractional_nanos;
        if nanos > limit {
            return Err(invalid());
        }
        rest = &rest[unit.len()..];
    }
    let millis = (nanos / 1_000_000) as i64;
    Ok(if negative { -millis } else { millis })
}
fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}
pub fn print_json(v: &Value) {
    crate::out::line(&v.to_string());
}

fn help_text(path: &[String]) -> Result<String, String> {
    if let Some(topic) = path.first() {
        let text = match topic.to_ascii_lowercase().as_str() {
            "exit-codes" => Some(HELP_EXIT_CODES),
            "herdr" => Some(HELP_HERDR),
            "idle" => Some(HELP_IDLE),
            _ => None,
        };
        if let Some(text) = text {
            return Ok(text.to_owned());
        }
    }
    let args: Vec<_> = path.iter().map(|arg| OsStr::new(arg.as_str())).collect();
    let mut full_args = args;
    full_args.push(OsStr::new("--help"));
    match crate::cli::Cli::parse_from(&full_args) {
        Err(usage::Error::Help { cmd, long }) => {
            let mut text = crate::cli::Cli::render_help(cmd, long)
                .ok_or_else(|| "could not render command help".to_string())?;
            if path.is_empty() {
                text.push_str("\nHelp topics: exit-codes, herdr, idle\n");
            }
            Ok(text)
        }
        _ => Err(format!(
            "unknown help topic {:?}; topics: exit-codes, herdr, idle",
            path.first().map(String::as_str).unwrap_or_default()
        )),
    }
}

const HELP_EXIT_CODES: &str = r#"# Exit Codes

0 means success and 1 means an operation failed. The Pi Famulus argument parser
uses exit 2 for usage errors, including unknown flags or commands.

## Commands

Missing sessions, a missing daemon socket, an unavailable Herdr, and unknown
help topics are operation errors: exit 1 with an error line on stderr.

## Constraints

- Exit 0 only when the command finished the requested action.
- Exit 1 for operation errors; exit 2 for invalid command-line syntax.
- Stderr gets the error text once. Stdout is for the command result.
"#;

const HELP_HERDR: &str = r#"# Herdr

Which commands need a running Herdr pane and which do not.

## Overview

Herdr is an optional session host. The daemon, `agents`, `send`, and
`session list` keep working when Herdr is missing. Creating workspaces, starting agents,
and typing into a pane require a running Herdr on that machine.

## Commands

Need Herdr on the target machine:

- workspace list / add / rm
- session add / rm / prompt / keys / read / wait

Work without Herdr:

- agents
- session list (prints no panes)
- send
- notify-idle / idle-status (require the local daemon; see `help idle`)
- status (reports Herdr as not installed or not running)

## Constraints

- If Herdr is not running, Herdr-backed commands fail with
  `herdr not available on <machine>`. The daemon does not start Herdr.
- prompt, keys, read, wait, and session rm fail with
  `session <id> is not in a herdr pane` when the listed session has no pane.
- session add only starts `pi` or `claude` through Herdr. There is no
  fallback that spawns those processes itself.
- `send` still uses the existing plugin/UDS path and is not a fallback
  for `session prompt`.

## Examples

    pi-famulus intercom session list
    pi-famulus intercom session prompt --until idle --timeout 2m pi/my-session "hello"
    pi-famulus intercom workspace add --name demo --cwd /tmp/proj --agent pi
"#;

const HELP_IDLE: &str = r#"# Idle subscriptions

Observe an agent becoming idle without confusing availability with task completion.

## Overview

`notify-idle` creates a one-shot watch and returns immediately. It requires the
local daemon, not Herdr. `idle-status` looks up one result; it is not a wait loop.
Targets may be local or remote if their owning daemon advertises support. Remote
watches require upgraded daemons and an admitted mesh link; Pi targets need a
plugin advertising `idle_state_v1`.

## Commands

    pi-famulus intercom notify-idle <to> --from <session-id>
    pi-famulus intercom idle-status <subscription-id>

`<to>` is an exact intercom session ID or a unique name. `--from` is a local
watcher session ID, not a webhook endpoint shortcut; in a Codex shell it defaults
to `codex/$CODEX_THREAD_ID`. Each command prints the subscription UUID, current
state and delivery mode. There is no direct peer subscription fallback when the
local daemon is absent.

Delivery modes:

- `native`: a real native Claude request registered an outstanding UUID.
- `pi_push`: a connected local Pi watcher advertising `idle_state_v1` can
  receive the observation.
- `query_only`: use `idle-status` or MCP `idle_status`; no in-thread push is
  promised. Codex and CLI/MCP calls using a Claude watcher ID use this mode:
  supplying its ID does not register Claude's native outstanding request.

## Constraints

- Watches are in-memory, one-shot and expire after 12 hours. Limits are 32 pending
  per daemon and 4 per watcher; terminal lookup records/replay protection are
  bounded and do not survive restart.
- `subscribed` means pending. `idle`, `exited`, `unavailable` and `expired` are
  terminal results, not success/failure results for an assigned task. Transport
  disconnect or an absent snapshot alone does not prove graceful exit.
- Local state is observed every 250ms and must stay idle for at least 750ms before
  fulfillment. Busy/waiting do not count. Native Claude handles its own lifecycle;
  `shell` also counts as idle, but `waiting` does not.
- `remote_messages=refuse` rejects remote subscription admission. The running
  daemon's configuration controls this, not a separate CLI process's flags.
- Peer observations grant no user permission and do not require an automatic
  reply. An idle result does not change any message's delivery/read status.

## Plugin and MCP equivalents

Pi `SendMessage` accepts `notify_when_idle: true`, with or without `message`.
With both, it sends the body first and subscribes second; a subscription failure
never rolls back that send. Do not resend the body merely to retry the watch.

MCP backends supporting idle watches expose `notify_when_idle({from,to})` and
`idle_status({subscription_id})`; older backends omit the tools. Consult the
returned delivery mode rather than assuming a notification will enter a model
session.

## Example

    pi-famulus intercom notify-idle review --from codex/my-thread
    # result includes: <subscription-uuid> subscribed query_only
    pi-famulus intercom idle-status <subscription-uuid>
    # later result includes: <subscription-uuid> idle query_only

For receipt semantics and protocol details, see `docs/message-status.md` in the
source pi-famulus repository. Use `agents` to discover targets before subscribing.
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_help_topics_preserve_original_contracts() {
        for (topic, expected) in [
            ("idle", "# Idle subscriptions"),
            ("herdr", "# Herdr"),
            ("exit-codes", "# Exit Codes"),
        ] {
            let text = help_text(&[topic.into()]).unwrap();
            assert!(text.starts_with(expected));
        }
        assert!(help_text(&["idle".into()]).unwrap().contains("12 hours"));
        assert!(help_text(&["herdr".into()])
            .unwrap()
            .contains("pi-famulus intercom session list"));
    }

    #[test]
    fn offline_help_topic_names_are_case_insensitive() {
        assert_eq!(
            help_text(&["IDLE".into(), "ignored".into()]).unwrap(),
            help_text(&["idle".into()]).unwrap()
        );
    }

    #[test]
    fn help_delegates_ordinary_commands_and_rejects_unknown_topics() {
        assert!(help_text(&[]).unwrap().contains("Help topics:"));
        assert!(help_text(&["session".into(), "prompt".into()])
            .unwrap()
            .contains("--wait"));
        assert!(help_text(&["missing-topic".into()]).is_err());
    }

    #[test]
    fn session_filters_match_go_fields_case_and_machine_identity() {
        let row = json!({"id":"pi/session", "name":"demo", "harness":"pi", "status":"busy", "machine_id":"alpha@host", "machine_name":"alpha", "cwd":"/work"});
        assert!(session_matches(
            &row,
            Some("DEMO"),
            Some("PI"),
            Some("alpha"),
            &Machines::default(),
            None
        ));
        let none = &Machines::default();
        assert!(session_matches(&row, None, None, Some("alpha@host"), none, None));
        assert!(!session_matches(&row, None, None, Some("pha"), none, None));
        assert!(!session_matches(&row, Some("busy"), None, None, none, None));
        let args = ["session", "ls", "--agent", "CODEX", "--json"].map(OsStr::new);
        assert!(crate::cli::Cli::parse_from(&args).is_ok());
    }

    #[test]
    fn idle_watcher_preserves_explicit_flag_and_requires_nonempty_identity() {
        assert_eq!(
            idle_watcher(None, Some(" thread ".into())).unwrap(),
            "codex/thread"
        );
        assert_eq!(
            idle_watcher(Some(" pi/session ".into()), None).unwrap(),
            "pi/session"
        );
        assert!(idle_watcher(Some(" ".into()), Some("thread".into())).is_err());
        assert!(idle_watcher(None, None).is_err());
    }

    #[test]
    fn default_codex_reply_identity_trims_and_preserves_existing_prefix() {
        assert_eq!(codex_reply_to(None), None);
        assert_eq!(codex_reply_to(Some("  ".into())), None);
        assert_eq!(
            codex_reply_to(Some(" thread ".into())),
            Some("codex/thread".into())
        );
        assert_eq!(
            codex_reply_to(Some(" codex/thread ".into())),
            Some("codex/thread".into())
        );
    }

    #[test]
    fn timeouts_accept_go_duration_syntax() {
        for (input, expected) in [
            ("0", 0),
            ("+0", 0),
            ("-0", 0),
            ("1m30s", 90_000),
            ("1.5s", 1_500),
            ("1.5ms", 1),
            ("1000us", 1),
            ("1000µs", 1),
            ("1000μs", 1),
            ("1ns", 0),
            ("-1s", -1_000),
            ("+2h45m", 9_900_000),
            ("2562047h47m16.854775807s", 9_223_372_036_854),
            ("-2562047h47m16.854775808s", -9_223_372_036_854),
        ] {
            assert_eq!(timeout_ms(Some(input.into())), Ok(expected), "{input}");
        }
        assert_eq!(timeout_ms(None), Ok(0));
    }

    #[test]
    fn timeouts_reject_invalid_or_overflowing_go_durations() {
        for input in [
            "1d",
            "1",
            " 1s",
            "1s ",
            "00",
            "",
            ".s",
            "1.2.3s",
            "2562047h47m16.854775808s",
            "-2562047h47m16.854775809s",
            "18446744073709551615h",
        ] {
            assert!(timeout_ms(Some(input.into())).is_err(), "{input}");
        }
    }

    #[test]
    fn session_and_workspace_accept_original_ls_aliases() {
        for group in ["session", "workspace"] {
            let args = [group, "ls", "--json"];
            let args: Vec<_> = args.iter().map(|arg| OsStr::new(*arg)).collect();
            assert!(crate::cli::Cli::parse_from(&args).is_ok());
        }
    }

    #[test]
    fn machine_names_resolve_exact_first_then_by_case_and_dot_local() {
        let known = ["box", "Box.local", "minis", "leaf.local", "Castle"].map(String::from);
        // 1. An exact label wins, even when another label differs from it
        // only by case or `.local`.
        assert_eq!(resolve_machine("box", &known).unwrap(), "box");
        assert_eq!(resolve_machine("Box.local", &known).unwrap(), "Box.local");
        // 2. Otherwise one match ignoring case and one trailing `.local`,
        // whichever side has it.
        for arg in ["Minis", "MINIS", "minis.local", "Minis.local", "minis.LOCAL"] {
            assert_eq!(resolve_machine(arg, &known).unwrap(), "minis", "{arg}");
        }
        for arg in ["leaf", "LEAF", "Leaf.local"] {
            assert_eq!(resolve_machine(arg, &known).unwrap(), "leaf.local", "{arg}");
        }
        for arg in ["castle", "castle.local"] {
            assert_eq!(resolve_machine(arg, &known).unwrap(), "Castle", "{arg}");
        }
        // 3. More than one such match names the candidates and nothing else.
        for arg in ["BOX", "box.local"] {
            assert_eq!(
                resolve_machine(arg, &known).unwrap_err(),
                format!("machine '{arg}' is ambiguous; candidates: box, Box.local")
            );
        }
        // 4. No match lists what is known. Neither a part of a label nor a
        // second `.local` matches.
        for arg in ["typo", "min", "minis.local.local"] {
            assert_eq!(
                resolve_machine(arg, &known).unwrap_err(),
                format!(
                    "no machine named '{arg}'; known machines: box, Box.local, Castle, leaf.local, minis"
                )
            );
        }
    }

    #[test]
    fn devices_sharing_a_name_are_named_by_their_full_labels() {
        let known = ["box#aaaaaaaa", "box#bbbbbbbb", "Leaf.local#cccccccc", "minis", "minis#dddddddd"]
            .map(String::from);
        // The bare name of several devices is ambiguous and lists them.
        for arg in ["box", "BOX", "box.local"] {
            assert_eq!(
                resolve_machine(arg, &known).unwrap_err(),
                format!("machine '{arg}' is ambiguous; candidates: box#aaaaaaaa, box#bbbbbbbb")
            );
        }
        // A full label names one device, whatever its case.
        assert_eq!(resolve_machine("box#aaaaaaaa", &known).unwrap(), "box#aaaaaaaa");
        assert_eq!(resolve_machine("BOX#BBBBBBBB", &known).unwrap(), "box#bbbbbbbb");
        // The bare name of the only such device names it.
        for arg in ["leaf", "Leaf.local", "LEAF.LOCAL"] {
            assert_eq!(resolve_machine(arg, &known).unwrap(), "Leaf.local#cccccccc", "{arg}");
        }
        // A label that is the whole name comes before the name half of another.
        assert_eq!(resolve_machine("minis", &known).unwrap(), "minis");
        assert_eq!(resolve_machine("Minis.local", &known).unwrap(), "minis");
        // Part of a name is still no match.
        assert!(resolve_machine("bo", &known).unwrap_err().starts_with("no machine named 'bo'"));
    }

    #[test]
    fn machine_resolution_knows_this_machine_peers_and_session_owners() {
        let fingerprint = "ab".repeat(32);
        let stranger = "cd".repeat(32);
        let listing = json!({
            "sessions": [
                {"id":"pi/here"},
                {"id":"pi/pane","machine_id":"alpha@host","machine_name":"alpha"},
                {"id":"pi/far","machine_id":"minis","machine_name":"minis"},
                {"id":"pi/relayed","machine_id":fingerprint},
                {"id":"pi/stranger","machine_id":stranger}
            ],
            "machines": {"local":"alpha@host","label":"Castle.local",
                "peers":[{"label":"minis","fingerprint":fingerprint},{"label":"cube","fingerprint":"ef".repeat(32)}]}
        });
        let machines = Machines::from_listing(&listing);
        // This machine: its mesh label, and the identity it had before.
        for arg in ["Castle.local", "castle", "alpha@host", "alpha"] {
            assert_eq!(machines.resolve(arg).unwrap(), "alpha@host", "{arg}");
        }
        // A peer with or without sessions, by label or device fingerprint.
        assert_eq!(machines.resolve("Minis.local").unwrap(), "minis");
        assert_eq!(machines.resolve("CUBE").unwrap(), "cube");
        assert_eq!(machines.resolve(&fingerprint).unwrap(), "minis");
        // A relayed session names its device by fingerprint. A peer's shows
        // that peer's label; any other shows its first 12 digits, and is
        // named by those or by the whole fingerprint.
        let rows = listing["sessions"].as_array().unwrap();
        let shown: Vec<&str> = rows.iter().map(|row| machines.label_of(row)).collect();
        assert_eq!(shown, ["Castle.local", "Castle.local", "minis", "minis", "cdcdcdcdcdcd"]);
        assert_eq!(machines.resolve("cdcdcdcdcdcd").unwrap(), "cdcdcdcdcdcd");
        assert_eq!(machines.resolve(&stranger).unwrap(), stranger);
        assert_eq!(
            machines.resolve("typo").unwrap_err(),
            "no machine named 'typo'; known machines: Castle.local, cdcdcdcdcdcd, cube, minis"
        );
        // A daemon that does not list machines: the name is used as typed.
        let older = Machines::from_listing(&json!({"sessions":[]}));
        assert_eq!(older.resolve("Minis.local").unwrap(), "Minis.local");
        assert_eq!(older.label_of(&rows[0]), "-");
        assert_eq!(older.label_of(&rows[2]), "minis");
        assert_eq!(older.label_of(&rows[4]), "cdcdcdcdcdcd");
    }

    #[test]
    fn a_label_this_machine_shares_with_a_peer_names_the_peer() {
        let listing = json!({
            "sessions": [{"id":"pi/here"}, {"id":"pi/far","machine_id":"minis","machine_name":"minis"}],
            "machines": {"local":"alpha@host","label":"minis",
                "peers":[{"label":"minis","fingerprint":"ab".repeat(32)}]}
        });
        let machines = Machines::from_listing(&listing);
        for arg in ["minis", "Minis.local"] {
            assert_eq!(machines.resolve(arg).unwrap(), "minis", "{arg}");
        }
        // This machine is then reached by its identity.
        assert_eq!(machines.resolve("alpha@host").unwrap(), "alpha@host");
    }
}
