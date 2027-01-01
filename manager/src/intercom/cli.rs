use super::config::Config;
use crate::proto::MeshPeerAction;
use serde_json::{json, Value};
use std::path::PathBuf;

/// What the command line overrides in the shared configuration file.
pub struct Options {
    /// The bridge socket to talk to (`--sock`).
    pub sock: Option<PathBuf>,
}

impl Options {
    /// No command-line overrides: the shared configuration file only.
    pub fn without_overrides() -> Self {
        Self { sock: None }
    }
}

/// A messaging command as `main` hands it over. The command line itself is
/// declared in `crate::cli`.
pub enum Command {
    /// Reachable local and remote agent sessions.
    Agents {
        query: Option<String>,
        json: bool,
        offline: bool,
        harness: Option<String>,
        machine: Option<String>,
        cwd: Option<String>,
    },
    /// Send text, or read it from stdin when omitted or '-'.
    Send {
        to: String,
        message: Vec<String>,
        reply_to: Option<String>,
    },
    Status {
        json: bool,
        machine: Option<String>,
    },
    NotifyIdle {
        to: String,
        from: Option<String>,
    },
    IdleStatus {
        subscription_id: String,
    },
    Session {
        action: SessionCommand,
    },
    Workspace {
        action: WorkspaceCommand,
    },
    Message {
        id: String,
    },
    Codex {
        action: CodexCommand,
    },
    Service {
        action: ServiceCommand,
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
        /// Herdr agent: pi, claude, or agy (agy is local only).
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
        /// Herdr agent: pi, claude, or agy (agy is local only).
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
    /// Remove a peer address from config and peer book, then hot-reload. Takes an address, or the IP a device last linked from; not a name or a fingerprint.
    Rm { addr: String },
    /// Stop dialling a device, until `resume` or `mesh reconnect <device>`. A link that is up stays, and one the device opens is taken. Takes a name, a fingerprint or an address.
    Pause { device: String },
    /// Dial a paused device again, now.
    Resume { device: String },
}

/// What `mesh status` prints, line by line. A test holds this and the
/// manual to every state the daemon can report.
const MESH_STATUS_HELP: &str = "\
Lines:

    identity  this machine: its name, root or member, the start of its device
              fingerprint, and when its credential expires
    mesh      active or inactive, the listen address, LAN discovery; a
              `mesh err` line gives the reason when it is inactive
    addrs     the addresses told to peers and written into invites: those the
              listener is bound to. Left out: 198.18.0.0/15 and container or
              VM bridges, which no other machine reaches. One address named
              in mesh.listen is told whatever it is, and nothing else: the
              daemon then listens only on that address. A name there is told
              as written, then the address it led to unless that is left out
    relay     off without a relay; else starting, connected, retrying or
              disabled (offline while no daemon runs), with URL and key pin
    peers     how many devices are known and connected, then a row for each:
              name, state, address. A device that is not connected shows the
              address being dialled, or the one retried next, and `(+N more)`
              for its other recorded addresses. Devices with the same name
              have the start of their fingerprint after it. An address where no device
              has answered is counted as unidentified and listed as `-`.
              `(root)` after the address marks the device that is the mesh
              root, as the root itself has stated; no mark: not known here
    remote    sessions on other machines that this one can reach

States of a peer row:

    connected-outbound  linked; this machine dialled the address shown
    connected-inbound   linked; the peer dialled. The address is the one
                        recorded for it at the IP the link comes from
    connecting          a dial to the address is in progress or about to start
    backoff             the last dial failed or left no link, err= says why;
                        it is retried after 1 to about 30 seconds. An address
                        whose key gives no pin is not dialled, and not retried
    standby             not dialled, because the device is linked through
                        another of its addresses
    paused              not dialled, because of `mesh peers pause`; a link
                        that the device opens is taken. A linked or offline
                        device that is paused has `(paused)` after its address
    disconnected        the link ended; the address is dialled again shortly
    self                the address leads back to this machine; not retried
    offline             no daemon is running; the row comes from the peer book

    kx=   the TLS key exchange of the link, for example X25519MLKEM768
    rtt=  the round trip of the last ping: <1ms, or milliseconds

--json prints one row for each address instead of one for each device, with
the same states. mesh.root_device_fp is the fingerprint of the root device,
and is left out when it is not known.
";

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
    /// Show the mesh identity, advertised addresses, relay and peer devices of this machine.
    #[usage(after_help = MESH_STATUS_HELP)]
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
    /// Force an immediate reconnect attempt on mesh peers and relay, or on one device only. All of them leaves paused devices out; naming one resumes it.
    Reconnect {
        /// Device name, fingerprint or address
        device: Option<String>,
    },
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
    /// Rename a device, or this machine when only a name is given (root only).
    Rename {
        /// The device, by name or fingerprint. Alone, the new name of this machine.
        device: String,
        /// The new name of the device.
        name: Option<String>,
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
                let mut text = format_network_status(&net);
                if let Some(note) = left_note(cfg, &net) {
                    text.push('\n');
                    text.push_str(&note);
                }
                text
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
            MeshPeersCommand::Pause { device } => super::mesh::commands::CommandOutput::line(
                crate::client::mesh_peer(home, MeshPeerAction::Pause, &device).await?,
            ),
            MeshPeersCommand::Resume { device } => super::mesh::commands::CommandOutput::line(
                crate::client::mesh_peer(home, MeshPeerAction::Resume, &device).await?,
            ),
        },
        MeshCommand::Reconnect { device } => super::mesh::commands::CommandOutput::line(match device {
            Some(device) => crate::client::mesh_peer(home, MeshPeerAction::Reconnect, &device).await?,
            None => crate::client::reconnect_messaging(home).await?,
        }),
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
        MeshCommand::Rename { device, name } => {
            // A single argument is the new name of this machine.
            let (device, name) = match name {
                Some(name) => (Some(device), name),
                None => (None, device),
            };
            super::mesh::commands::rename(cfg, device.as_deref(), &name)?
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
            let device = own_fingerprint(cfg);
            let left = super::mesh::commands::leave(cfg, yes, forget_root, force);
            crate::lifecycle::log_line(
                home,
                &format!(
                    "mesh leave (yes={yes} forget-root={forget_root} force={force}) by {}, version {}, device {device}: {}",
                    invoked_by(),
                    crate::VERSION,
                    match &left {
                        Ok(output) => &output.stdout,
                        Err(error) => error,
                    }
                ),
            );
            left?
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

/// The fingerprint of this machine's device, for the log.
fn own_fingerprint(cfg: &Config) -> String {
    use super::mesh::identity::{fingerprint, load_mesh, MeshIdentity};
    match load_mesh(&cfg.state_dir.join("mesh")) {
        MeshIdentity::Ready(loaded) => fingerprint(loaded.device.spki()),
        MeshIdentity::Absent => "none".into(),
        MeshIdentity::Corrupt(reason) => format!("unreadable ({reason})"),
    }
}

/// This process and the programs that started it, nearest first. Programs
/// only: the arguments of a shell can hold an invite or a passphrase.
fn invoked_by() -> String {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut chain = format!("pid {}", std::process::id());
    #[cfg(unix)]
    {
        let mut pid = std::os::unix::process::parent_id();
        for _ in 0..8 {
            if pid <= 1 {
                break;
            }
            let shown = crate::sys::command_std("ps")
                .args(["-o", "ppid=", "-o", "comm=", "-p", &pid.to_string()])
                .output()
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
                .unwrap_or_default();
            let (parent, program) = shown.split_once(char::is_whitespace).unwrap_or(("", "?"));
            let program: String = program.trim().chars().filter(|ch| !ch.is_control()).collect();
            chain.push_str(&format!(" < {pid} {program}"));
            pid = parent.parse().unwrap_or(0);
        }
    }
    chain
}

/// Why this machine has no mesh identity, when one that it left is kept.
fn left_note(cfg: &Config, net: &crate::proto::NetworkStatusOk) -> Option<String> {
    if net.mesh.as_ref().is_some_and(|mesh| !mesh.device_fp.is_empty()) {
        return None;
    }
    let (left_at, kept) = super::mesh::identity::left_identities(&cfg.state_dir).into_iter().next()?;
    Some(format!(
        "left mesh: {} by `mesh leave`; the identity is kept in {}",
        crate::fmt::datetime(left_at),
        kept.display()
    ))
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
    // One row for each device, however many addresses are recorded for it.
    let devices = super::mesh::devices::devices(&net.peers);
    if devices.is_empty() {
        lines.push("peers:    (none)".to_string());
    } else {
        lines.push(format!(
            "peers:    {}",
            super::mesh::devices::headline(&devices)
        ));
        for (device, name) in devices.iter().zip(super::mesh::devices::labels(&devices)) {
            let p = device.row;
            let root = if device.is_root(net.mesh.as_ref()) { " (root)" } else { "" };
            let paused = if device.paused() && p.state != "paused" { " (paused)" } else { "" };
            let kx = if p.tls_kx.is_empty() {
                String::new()
            } else {
                format!("  kx={}", p.tls_kx)
            };
            let rtt = p
                .rtt_ms
                .map(|ms| format!("  rtt={}", format_rtt_ms(ms)))
                .unwrap_or_default();
            let wire = p
                .wire
                .map(|version| format!("  wire={version}"))
                .unwrap_or_default();
            let err = if p.reason.is_empty() {
                String::new()
            } else {
                format!("  err={}", p.reason)
            };
            lines.push(format!(
                "  {name:<16}  {:<18}  {}{root}{paused}{kx}{rtt}{wire}{err}",
                p.state,
                device.address_cell()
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

/// Run a messaging command. The bridge socket it talks to is resolved here
/// for all of them: the one in the configuration, or `--sock`.
pub async fn run(home: PathBuf, options: Options, action: Command) -> Result<(), String> {
    let cfg = Config::load(&home, &options)?;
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
            note_truncated(&listing);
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
        Command::Message { id } => json!({"op":"message_status","message_id":id}),
        Command::Codex { action } => return super::native::codex_helper(action).await,
        Command::Service { action } => {
            return super::service::run(&home, &cfg, &options, action).await
        }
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
    if op == "message_status" {
        // The daemon answers `unknown` for an id it holds no record of. A
        // record always says when it last changed.
        if r.get("updated_at").is_none() {
            return Err(format!(
                "unknown message id {:?}: the daemon has no record of it",
                text(&req, "message_id")
            ));
        }
        let mut line = format!("{} {}", text(&r, "message_id"), text(&r, "status"));
        let last_hop = text(&r, "last_hop");
        if !last_hop.is_empty() {
            line.push_str(&format!(" last_hop={last_hop}"));
        }
        crate::out::line(&line);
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
    if op == "list" {
        note_truncated(&r);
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

/// Say on stderr that the rows printed are not all there are.
fn note_truncated(reply: &Value) {
    if reply["truncated"] == true {
        eprintln!("note: the session list is truncated; some sessions are not shown");
    }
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
    match list_sessions(cfg, false).await {
        Ok(reply) => resolve_listed(&reply, target),
        Err(_) => Ok(target.into()),
    }
}

/// The id to send to for `target`, given the daemon's `list` reply.
fn resolve_listed(reply: &Value, target: &str) -> Result<String, String> {
    // A name can also belong to a row that was cut: the daemon, which has
    // them all, resolves it.
    if reply["truncated"] == true {
        return Ok(target.into());
    }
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

/// A machine name as `--machine` compares it when no label is spelled
/// exactly so: without regard to case or to one trailing `.local`.
pub(in crate::intercom) fn fold_machine_name(name: &str) -> String {
    let name = name.to_lowercase();
    name.strip_suffix(".local")
        .map(str::to_string)
        .unwrap_or(name)
}

/// The machine `arg` names among `known` labels: the label spelled exactly
/// so, else the only one that matches once case and one trailing `.local`
/// are ignored on both sides. Devices that share a name are labelled
/// `name#<start of fingerprint>`; failing the above, `arg` is such a name.
fn resolve_machine(arg: &str, known: &[String]) -> Result<String, String> {
    if known.iter().any(|label| label == arg) {
        return Ok(arg.into());
    }
    let fold = fold_machine_name;
    let mut labels: Vec<&str> = known.iter().map(String::as_str).collect();
    labels.sort_by_key(|label| (label.to_lowercase(), *label));
    labels.dedup();
    let wanted = fold(arg);
    let mut hits: Vec<&str> = labels
        .iter()
        .copied()
        .filter(|label| fold(label) == wanted)
        .collect();
    if hits.is_empty() {
        let shares = |label: &str| {
            label
                .split_once('#')
                .is_some_and(|(name, _)| fold(name) == wanted)
        };
        hits = labels
            .iter()
            .copied()
            .filter(|label| shares(label))
            .collect();
    }
    match hits.as_slice() {
        [label] => Ok((*label).into()),
        [] => Err(format!(
            "no machine named '{arg}'; known machines: {}",
            labels.join(", ")
        )),
        _ => Err(format!(
            "machine '{arg}' is ambiguous; candidates: {}",
            hits.join(", ")
        )),
    }
}

/// The machines `--machine` can name, from the daemon's session listing:
/// this machine, the mesh peers the daemon can route to (with or without
/// sessions) and the owner of every listed session.
#[derive(Default)]
struct Machines {
    /// The listing was cut: an owner known only from its rows may be missing.
    truncated: bool,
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
        let (local, label) = (
            text(info, "local").to_string(),
            text(info, "label").to_string(),
        );
        let mut known = Self {
            truncated: reply["truncated"] == true,
            listed: true,
            local,
            label,
            ..Self::default()
        };
        known
            .aliases
            .push((known.local.clone(), known.local.clone()));
        if let Some((name, _)) = known.local.split_once('@') {
            known.aliases.push((name.into(), known.local.clone()));
        }
        for peer in info["peers"].as_array().into_iter().flatten() {
            known.remote.push(text(peer, "label").into());
            known
                .peers
                .push((text(peer, "fingerprint").into(), text(peer, "label").into()));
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
        let hit = match self
            .peers
            .iter()
            .chain(&self.aliases)
            .find(|(alias, _)| alias == arg)
        {
            Some((_, machine)) if !labelled(arg) => machine.clone(),
            _ => {
                let own = if self.label.is_empty() {
                    &self.local
                } else {
                    &self.label
                };
                let mut known = self.remote.clone();
                known.push(own.clone());
                match resolve_machine(arg, &known) {
                    Err(e) if self.truncated && e.starts_with("no machine named") => {
                        return Ok(arg.into())
                    }
                    hit => hit?,
                }
            }
        };
        // This machine's label means this machine, unless a peer has it too.
        Ok(if hit == self.label && !labelled(&hit) {
            self.local.clone()
        } else {
            hit
        })
    }

    /// How the owner of a remote session is shown when its row has no
    /// machine name. A relayed session is owned by a device fingerprint: a
    /// mesh peer's shows that peer's label, any other its first 12 digits.
    fn owner_label<'a>(&'a self, owner: &'a str) -> &'a str {
        match self
            .peers
            .iter()
            .find(|(fingerprint, _)| fingerprint == owner)
        {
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
        names
            .into_iter()
            .find(|name| !name.is_empty())
            .unwrap_or("-")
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    /// One per-address row as the daemon reports it.
    fn peer_row(
        name: &str,
        fp: &str,
        address: &str,
        state: &str,
    ) -> crate::proto::PeerDetailStatus {
        crate::proto::PeerDetailStatus {
            name: name.into(),
            fingerprint: fp.into(),
            address: address.into(),
            source: "handshake".into(),
            state: state.into(),
            pinned: !fp.is_empty(),
            ..Default::default()
        }
    }

    /// leaf's view of a four-machine mesh: cube and minis are linked, castle
    /// is down and has four addresses on record.
    fn four_machine_mesh() -> crate::proto::NetworkStatusOk {
        let linked =
            |name: &str, fp: &str, address: &str, rtt_ms: u64| crate::proto::PeerDetailStatus {
                tls_kx: "X25519MLKEM768".into(),
                rtt_ms: Some(rtt_ms),
                ..peer_row(name, fp, address, "connected-outbound")
            };
        let castle = |address: &str, state: &str, reason: &str, retry_at_ms: Option<u64>| {
            crate::proto::PeerDetailStatus {
                reason: reason.into(),
                retry_at_ms,
                all_addrs: [
                    "192.168.50.5:7447",
                    "100.86.59.51:7447",
                    "192.168.50.248:7447",
                    "[fd7a:115c:a1e0:ab12:4843:cd96:6256:3b33]:7447",
                ]
                .iter()
                .map(|addr| crate::proto::PeerAddrInfo {
                    addr: (*addr).into(),
                    source: "handshake".into(),
                    last_seen_ms: 1,
                })
                .collect(),
                ..peer_row("castle", "cc", address, state)
            }
        };
        crate::proto::NetworkStatusOk {
            enabled: true,
            state: "active".into(),
            name: "leaf.local".into(),
            machine: "leaf.local@leaf".into(),
            peers: vec![
                linked("cube", "aa", "192.168.50.175:7447", 13),
                linked("minis", "bb", "192.168.50.197:7447", 49),
                castle(
                    "192.168.50.5:7447",
                    "backoff",
                    "connect timed out",
                    Some(9_000),
                ),
                castle(
                    "100.86.59.51:7447",
                    "backoff",
                    "connect timed out",
                    Some(4_000),
                ),
                castle(
                    "192.168.50.248:7447",
                    "backoff",
                    "No route to host (os error 113)",
                    Some(2_000),
                ),
                castle(
                    "[fd7a:115c:a1e0:ab12:4843:cd96:6256:3b33]:7447",
                    "backoff",
                    "connect timed out",
                    Some(7_000),
                ),
            ],
            ..Default::default()
        }
    }

    /// The `peers:` line of `mesh status` and the rows under it.
    fn peers_section(net: &crate::proto::NetworkStatusOk) -> Vec<String> {
        let text = format_network_status(net);
        let lines: Vec<&str> = text.lines().collect();
        let start = lines
            .iter()
            .position(|line| line.starts_with("peers:"))
            .unwrap_or_else(|| panic!("no peers line:\n{text}"));
        let rows = lines[start + 1..]
            .iter()
            .take_while(|line| line.starts_with("  "));
        std::iter::once(&lines[start])
            .chain(rows)
            .map(|line| line.to_string())
            .collect()
    }

    #[test]
    fn mesh_status_counts_devices_and_gives_each_one_row() {
        assert_eq!(
            peers_section(&four_machine_mesh()),
            [
                "peers:    3 devices, 2 connected",
                "  cube              connected-outbound  192.168.50.175:7447  kx=X25519MLKEM768  rtt=13ms",
                "  minis             connected-outbound  192.168.50.197:7447  kx=X25519MLKEM768  rtt=49ms",
                // The address that is retried next, and how many more castle has.
                "  castle            backoff             192.168.50.248:7447 (+3 more)  err=No route to host (os error 113)",
            ]
        );
    }

    #[test]
    fn mesh_status_marks_the_device_that_is_known_to_be_the_root() {
        let mut net = four_machine_mesh();
        let castle = net.peers[3].fingerprint.clone();
        let marked = |net: &crate::proto::NetworkStatusOk| -> Vec<String> {
            let rows = peers_section(net);
            rows.into_iter().filter(|row| row.contains("(root)")).collect()
        };
        net.mesh = Some(crate::proto::MeshDetailStatus {
            root_device_fp: castle,
            ..Default::default()
        });
        assert_eq!(
            marked(&net),
            ["  castle            backoff             192.168.50.248:7447 (+3 more) (root)  err=No route to host (os error 113)"]
        );
        // Not known: no row has the mark, and one without a fingerprint
        // is no match for that.
        net.mesh = Some(Default::default());
        net.peers.push(peer_row("root", "", "192.168.50.9:7447", "backoff"));
        assert_eq!(marked(&net), [""; 0]);
    }

    #[test]
    fn mesh_status_shows_the_address_being_dialled_for_a_device_that_is_down() {
        let mut net = four_machine_mesh();
        let dialling = &mut net.peers[3];
        (dialling.state, dialling.reason, dialling.retry_at_ms) =
            ("connecting".into(), String::new(), None);
        assert_eq!(
            peers_section(&net)[3],
            "  castle            connecting          100.86.59.51:7447 (+3 more)"
        );
    }

    #[test]
    fn mesh_status_lists_an_address_no_device_answered_at_as_unidentified() {
        let mut net = four_machine_mesh();
        net.peers.insert(
            1,
            crate::proto::PeerDetailStatus {
                reason: "Connection refused (os error 111)".into(),
                source: "lan".into(),
                ..peer_row("", "", "192.168.50.9:7447", "backoff")
            },
        );
        let section = peers_section(&net);
        assert_eq!(
            section[0],
            "peers:    3 devices, 2 connected, 1 unidentified address"
        );
        assert_eq!(
            section[4],
            "  -                 backoff             192.168.50.9:7447  err=Connection refused (os error 111)",
            "after the devices: {section:?}"
        );
        net.peers.truncate(2);
        assert_eq!(
            peers_section(&net)[0],
            "peers:    1 device, 1 connected, 1 unidentified address"
        );
    }

    /// Every state the daemon gives a peer row, the mesh or the relay entry
    /// of `mesh status`, read from the code that writes them: `x.state =
    /// "..."`, a `state: "..."` field and the `"connected-..."` literals.
    fn states_the_code_writes() -> std::collections::BTreeSet<String> {
        let mut found = std::collections::BTreeSet::new();
        for source in [include_str!("mesh/transport.rs"), include_str!("mod.rs")] {
            // The code above the unit tests, whatever the line endings of the checkout.
            let source = source.replace("\r\n", "\n");
            let source = source.split("#[cfg(test)]\nmod tests").next().unwrap();
            for marker in [".state = \"", "state: \"", "\"connected-"] {
                for (at, _) in source.match_indices(marker) {
                    let start = at + marker.find('"').unwrap() + 1;
                    let literal = &source[start..start + source[start..].find('"').unwrap()];
                    if !literal.is_empty()
                        && literal.chars().all(|c| c.is_ascii_lowercase() || c == '-')
                    {
                        found.insert(literal.to_string());
                    }
                }
            }
        }
        found
    }

    #[test]
    fn mesh_status_help_and_the_manual_explain_every_line_and_every_state() {
        let states = states_the_code_writes();
        for known in [
            "connecting",
            "backoff",
            "standby",
            "self",
            "disconnected",
            "connected-inbound",
            "connected-outbound",
            "offline",
        ] {
            assert!(
                states.contains(known),
                "the scan of the code missed {known:?}: {states:?}"
            );
        }
        let args = ["mesh", "status", "--help"].map(OsStr::new);
        let help = match crate::cli::Cli::parse_from(&args) {
            Err(usage::Error::Help { cmd, long }) => {
                crate::cli::Cli::render_help(cmd, long).expect("mesh status has a help page")
            }
            _ => panic!("`mesh status --help` did not print help"),
        };
        let manual = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/cli.md"));
        let manual = &manual[manual
            .find("### Reading `mesh status`")
            .expect("the manual has a section on reading mesh status")..];
        let manual = &manual[..manual[4..].find("\n## ").unwrap_or(manual.len() - 4) + 4];
        for (name, text) in [
            ("`mesh status --help`", help.as_str()),
            ("docs/cli.md", manual),
        ] {
            for line in [
                "identity",
                "mesh",
                "addrs",
                "relay",
                "peers",
                "remote",
                "kx=",
                "rtt=",
                "--json",
                "unidentified",
            ] {
                assert!(
                    text.contains(line),
                    "{name} does not explain {line:?}:\n{text}"
                );
            }
            assert!(
                text.contains("listens only on that address"),
                "{name} does not say what naming an address in mesh.listen costs:\n{text}"
            );
            let words: std::collections::BTreeSet<&str> = text
                .split(|c: char| !(c.is_ascii_lowercase() || c == '-'))
                .collect();
            for state in &states {
                assert!(
                    words.contains(state.as_str()),
                    "{name} does not explain the state {state:?}:\n{text}"
                );
            }
        }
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
        assert!(session_matches(
            &row,
            None,
            None,
            Some("alpha@host"),
            none,
            None
        ));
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
        for arg in [
            "Minis",
            "MINIS",
            "minis.local",
            "Minis.local",
            "minis.LOCAL",
        ] {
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
        let known = [
            "box#aaaaaaaa",
            "box#bbbbbbbb",
            "Leaf.local#cccccccc",
            "minis",
            "minis#dddddddd",
        ]
        .map(String::from);
        // The bare name of several devices is ambiguous and lists them.
        for arg in ["box", "BOX", "box.local"] {
            assert_eq!(
                resolve_machine(arg, &known).unwrap_err(),
                format!("machine '{arg}' is ambiguous; candidates: box#aaaaaaaa, box#bbbbbbbb")
            );
        }
        // A full label names one device, whatever its case.
        assert_eq!(
            resolve_machine("box#aaaaaaaa", &known).unwrap(),
            "box#aaaaaaaa"
        );
        assert_eq!(
            resolve_machine("BOX#BBBBBBBB", &known).unwrap(),
            "box#bbbbbbbb"
        );
        // The bare name of the only such device names it.
        for arg in ["leaf", "Leaf.local", "LEAF.LOCAL"] {
            assert_eq!(
                resolve_machine(arg, &known).unwrap(),
                "Leaf.local#cccccccc",
                "{arg}"
            );
        }
        // A label that is the whole name comes before the name half of another.
        assert_eq!(resolve_machine("minis", &known).unwrap(), "minis");
        assert_eq!(resolve_machine("Minis.local", &known).unwrap(), "minis");
        // Part of a name is still no match.
        assert!(resolve_machine("bo", &known)
            .unwrap_err()
            .starts_with("no machine named 'bo'"));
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
        assert_eq!(
            shown,
            [
                "Castle.local",
                "Castle.local",
                "minis",
                "minis",
                "cdcdcdcdcdcd"
            ]
        );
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

    #[test]
    fn a_truncated_list_leaves_names_and_machines_to_the_daemon() {
        let listing = |truncated: bool| {
            json!({
                "sessions": [{"id":"claude/one","name":"worker"}],
                "machines": {"local":"alpha@host","label":"alpha","peers":[]},
                "truncated": truncated,
            })
        };
        // Another session called "worker" may be past the cut.
        assert_eq!(resolve_listed(&listing(true), "worker").unwrap(), "worker");
        assert_eq!(
            resolve_listed(&listing(false), "worker").unwrap(),
            "claude/one"
        );
        // So may the only session of a machine.
        let cut = Machines::from_listing(&listing(true)).resolve("other");
        assert_eq!(cut.unwrap(), "other");
        let whole = Machines::from_listing(&listing(false)).resolve("other");
        assert!(whole.unwrap_err().starts_with("no machine named"));
    }
}
