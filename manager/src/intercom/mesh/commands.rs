use super::identity::{
    encode_invite_peer, encode_invite_relay_full, encode_root_pubkey, fingerprint, forget_mesh,
    hex_encode, is_fingerprint, join_local, load_mesh, parse_invite_hints, restore_root,
    root_key_present, set_mesh_aside, LoadedMesh, MeshIdentity, RegistryLock, RootAuthority, RootBackup,
};
use crate::intercom::config::Config;
use serde_json::json;
use std::io::Read;
use std::path::{Path, PathBuf};

pub const DEFAULT_MEMBER_VALIDITY_MS: u64 = 7 * 86_400_000;
pub const DEFAULT_INVITE_TTL_MS: u64 = 86_400_000;

pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
    pub secret: bool,
}

impl std::fmt::Debug for CommandOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandOutput")
            .field(
                "stdout",
                &if self.secret {
                    "<redacted>"
                } else {
                    self.stdout.as_str()
                },
            )
            .field("stderr", &self.stderr)
            .field("secret", &self.secret)
            .finish()
    }
}

impl CommandOutput {
    pub fn line(text: impl Into<String>) -> Self {
        Self {
            stdout: text.into(),
            stderr: String::new(),
            secret: false,
        }
    }

    fn secret(text: impl Into<String>) -> Self {
        Self {
            stdout: text.into(),
            stderr: String::new(),
            secret: true,
        }
    }
}

pub fn read_passphrase(file: Option<&Path>) -> Result<String, String> {
    if let Some(path) = file {
        return std::fs::read_to_string(path)
            .map(|text| passphrase_text(&text))
            .map_err(|error| error.to_string());
    }
    let stdin = std::io::stdin();
    #[cfg(any(unix, windows))]
    {
        use std::io::IsTerminal;
        if stdin.is_terminal() {
            return read_tty_passphrase();
        }
    }
    read_stdin_passphrase(stdin.lock(), false)
}

fn passphrase_text(text: &str) -> String {
    text.trim_end_matches(['\r', '\n']).to_string()
}

fn read_stdin_passphrase(
    mut input: impl std::io::BufRead,
    interactive: bool,
) -> Result<String, String> {
    let mut body = String::new();
    if interactive {
        input.read_line(&mut body)
    } else {
        input.read_to_string(&mut body)
    }
    .map_err(|error| error.to_string())?;
    Ok(passphrase_text(&body))
}

#[cfg(unix)]
static TTY_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
#[cfg(unix)]
static PREV_SIGINT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(libc::SIG_DFL);
#[cfg(unix)]
static PREV_SIGTERM: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(libc::SIG_DFL);
#[cfg(unix)]
static PREV_SIGHUP: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(libc::SIG_DFL);
#[cfg(unix)]
static mut TTY_OLD: libc::termios = unsafe { std::mem::zeroed() };

#[cfg(unix)]
extern "C" fn restore_tty_echo(sig: i32) {
    use std::sync::atomic::Ordering;
    let previous = match sig {
        libc::SIGINT => PREV_SIGINT.load(Ordering::SeqCst),
        libc::SIGTERM => PREV_SIGTERM.load(Ordering::SeqCst),
        libc::SIGHUP => PREV_SIGHUP.load(Ordering::SeqCst),
        _ => libc::SIG_DFL,
    };
    // An inherited ignored signal must not turn echo back on mid-prompt.
    if previous == libc::SIG_IGN {
        return;
    }
    let fd = TTY_FD.swap(-1, Ordering::SeqCst);
    if fd >= 0 {
        unsafe {
            libc::tcsetattr(fd, libc::TCSANOW, &raw const TTY_OLD);
        }
    }
    unsafe {
        libc::signal(sig, previous);
        libc::raise(sig);
    }
}

#[cfg(unix)]
struct TtyEchoGuard {
    fd: i32,
    old: libc::termios,
}

#[cfg(unix)]
impl TtyEchoGuard {
    fn disable(fd: i32) -> Result<Self, String> {
        use std::sync::atomic::Ordering;
        unsafe {
            let mut old = std::mem::zeroed::<libc::termios>();
            if libc::tcgetattr(fd, &mut old) != 0 {
                return Err("failed to read terminal settings".into());
            }
            let mut raw = old;
            raw.c_lflag &= !libc::ECHO;
            TTY_OLD = old;
            TTY_FD.store(fd, Ordering::SeqCst);
            if libc::tcsetattr(fd, libc::TCSANOW, &raw) != 0 {
                TTY_FD.store(-1, Ordering::SeqCst);
                return Err("failed to disable echo; passphrase not read".into());
            }
            Ok(Self { fd, old })
        }
    }
}

#[cfg(unix)]
impl Drop for TtyEchoGuard {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSANOW, &self.old);
        }
        TTY_FD.store(-1, Ordering::SeqCst);
    }
}

#[cfg(unix)]
struct TtySignalGuard;

#[cfg(unix)]
impl TtySignalGuard {
    fn install() -> Self {
        use std::sync::atomic::Ordering;
        let handler = restore_tty_echo as extern "C" fn(libc::c_int) as libc::sighandler_t;
        unsafe {
            PREV_SIGINT.store(libc::signal(libc::SIGINT, handler), Ordering::SeqCst);
            PREV_SIGTERM.store(libc::signal(libc::SIGTERM, handler), Ordering::SeqCst);
            PREV_SIGHUP.store(libc::signal(libc::SIGHUP, handler), Ordering::SeqCst);
        }
        Self
    }
}

#[cfg(unix)]
impl Drop for TtySignalGuard {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        unsafe {
            libc::signal(libc::SIGINT, PREV_SIGINT.load(Ordering::SeqCst));
            libc::signal(libc::SIGTERM, PREV_SIGTERM.load(Ordering::SeqCst));
            libc::signal(libc::SIGHUP, PREV_SIGHUP.load(Ordering::SeqCst));
        }
    }
}

#[cfg(unix)]
fn read_passphrase_from_tty(tty: &std::fs::File) -> Result<String, String> {
    use std::os::fd::AsRawFd;
    let _signals = TtySignalGuard::install();
    let _echo = TtyEchoGuard::disable(tty.as_raw_fd())?;
    prompt_passphrase(std::io::BufReader::new(tty))
}

#[cfg(unix)]
fn read_tty_passphrase() -> Result<String, String> {
    let tty = std::fs::File::open("/dev/tty").map_err(|error| error.to_string())?;
    read_passphrase_from_tty(&tty)
}

#[cfg(windows)]
fn read_tty_passphrase() -> Result<String, String> {
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleMode, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT,
        STD_INPUT_HANDLE,
    };

    struct ConsoleEchoGuard {
        handle: HANDLE,
        original_mode: u32,
    }

    impl Drop for ConsoleEchoGuard {
        fn drop(&mut self) {
            unsafe { SetConsoleMode(self.handle, self.original_mode) };
        }
    }

    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let mut original_mode = 0;
    if handle.is_null()
        || handle == INVALID_HANDLE_VALUE
        || unsafe { GetConsoleMode(handle, &mut original_mode) } == 0
    {
        return Err("failed to read terminal settings".into());
    }
    let guard = ConsoleEchoGuard {
        handle,
        original_mode,
    };
    let hidden_mode = (original_mode | ENABLE_LINE_INPUT) & !ENABLE_ECHO_INPUT;
    if unsafe { SetConsoleMode(handle, hidden_mode) } == 0 {
        return Err("failed to disable echo; passphrase not read".into());
    }
    let result = prompt_passphrase(std::io::stdin().lock());
    drop(guard);
    result
}

#[cfg(any(unix, windows))]
fn prompt_passphrase(input: impl std::io::BufRead) -> Result<String, String> {
    eprint!("Passphrase: ");
    let result = read_stdin_passphrase(input, true);
    eprintln!();
    result
}

fn identity_dir(config: &Config) -> PathBuf {
    config.state_dir.join("mesh")
}

fn ready(config: &Config) -> Result<LoadedMesh, String> {
    match load_mesh(&identity_dir(config)) {
        MeshIdentity::Absent => Err("not in a mesh".into()),
        MeshIdentity::Corrupt(reason) => Err(format!("corrupt: {reason}")),
        MeshIdentity::Ready(loaded) => Ok(*loaded),
    }
}

fn require_root(loaded: &LoadedMesh) -> Result<&RootAuthority, String> {
    loaded
        .root
        .as_ref()
        .ok_or_else(|| "this machine is not the mesh root".into())
}

pub fn parse_duration_ms(text: &str) -> Result<u64, String> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    if number.is_empty() {
        return Err(format!("invalid duration {text:?}"));
    }
    let count: u64 = number
        .parse()
        .map_err(|_| format!("invalid duration {text:?}"))?;
    let ms = match unit {
        "" | "s" | "sec" | "secs" => count.checked_mul(1000),
        "m" | "min" | "mins" => count.checked_mul(60_000),
        "h" | "hr" | "hour" | "hours" => count.checked_mul(3_600_000),
        "d" | "day" | "days" => count.checked_mul(86_400_000),
        "ms" => Some(count),
        _ => None,
    };
    ms.filter(|value| *value > 0)
        .ok_or_else(|| format!("invalid duration {text:?}"))
}

pub fn create(config: &Config, name: Option<&str>, now_ms: u64) -> Result<CommandOutput, String> {
    match load_mesh(&identity_dir(config)) {
        MeshIdentity::Absent => {}
        MeshIdentity::Corrupt(reason) => return Err(format!("corrupt: {reason}")),
        MeshIdentity::Ready(_) => return Err("already in a mesh".into()),
    }
    let name = name
        .map(str::to_string)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| config.default_device_name());
    let initialized = RootAuthority::init(
        &identity_dir(config),
        &name,
        now_ms,
        DEFAULT_MEMBER_VALIDITY_MS,
    )
    .map_err(|error| match error {
        super::identity::IdentityError::AlreadyInitialized => "already in a mesh".into(),
        other => other.to_string(),
    })?;
    Ok(CommandOutput::line(format!(
        "created mesh {} as {}",
        fingerprint(initialized.authority.root_spki()),
        fingerprint(initialized.device.spki())
    )))
}

pub fn invite(
    config: &Config,
    ttl: Option<&str>,
    json: bool,
    now_ms: u64,
) -> Result<CommandOutput, String> {
    invite_with_options(config, ttl, None, false, json, now_ms)
}

pub fn invite_with_options(
    config: &Config,
    ttl: Option<&str>,
    addr: Option<&str>,
    no_relay: bool,
    json: bool,
    now_ms: u64,
) -> Result<CommandOutput, String> {
    let loaded = ready(config)?;
    require_root(&loaded)?;
    let ttl_ms = match ttl {
        Some(text) => parse_duration_ms(text)?,
        None => DEFAULT_INVITE_TTL_MS,
    };
    if ttl_ms > DEFAULT_INVITE_TTL_MS {
        return Err("invite TTL must not exceed 24h".into());
    }
    let device_fp = fingerprint(loaded.device.spki());
    let mut peer_hints = Vec::new();
    let mut note = String::new();
    if let Some(explicit) = addr.map(str::trim).filter(|s| !s.is_empty()) {
        // A machine that joins records only what it can dial.
        if !super::peers::dialable(explicit) {
            return Err(format!("invalid invite address {explicit:?}; expected host:port"));
        }
        peer_hints.push(encode_invite_peer(explicit, &device_fp, &loaded.name));
    } else {
        let listen = config.effective_mesh_listen();
        let bound = super::net::would_bind(listen);
        let mut told = super::net::advertised_addrs(listen, bound);
        if bound.is_none() && super::peers::dialable(listen) {
            // A name with a port that does not resolve on this machine: the
            // machine that joins resolves it itself.
            let host = listen.rsplit_once(':').map_or(listen, |(host, _)| host);
            note = format!("note: {host} did not resolve on this machine; the invite carries {listen} as it is written");
            told.push(listen.to_string());
        }
        for adv in told {
            peer_hints.push(encode_invite_peer(&adv, &device_fp, &loaded.name));
        }
    }
    if !no_relay {
        if let Some(crate::intercom::config::RelaySection::Valid(relay)) = &config.relay {
            peer_hints.push(encode_invite_relay_full(
                relay.url(),
                relay.key(),
                relay.transport(),
                relay.ohttp_relay(),
                relay.ohttp_gateway(),
                Some(relay.ohttp_streaming()),
            ));
        }
    }
    let mut authority =
        RootAuthority::load(&identity_dir(config)).map_err(|error| error.to_string())?;
    let token = authority
        .create_invite(now_ms, ttl_ms, peer_hints)
        .map_err(|error| error.to_string())?;
    let id = authority
        .last_invite_id()
        .ok_or_else(|| "invite id missing".to_string())?;
    if json {
        let mut output = CommandOutput::secret(
            serde_json::to_string(&json!({
                "id": id,
                "token": token.expose_secret(),
            }))
            .expect("invite json"),
        );
        output.stderr = note;
        return Ok(output);
    }
    let mut output = CommandOutput::secret(token.expose_secret().to_string());
    output.stderr = if note.is_empty() { format!("invite-id {id}") } else { format!("invite-id {id}\n{note}") };
    Ok(output)
}

pub fn update_config_messaging(
    home: &Path,
    mutate: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<(), String>,
) -> Result<(), String> {
    let path = crate::intercom::config::unified_path(home);
    let mut root = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&text)
            .map_err(|e| format!("parse {}: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let entry = root
        .entry("messaging")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let messaging = entry
        .as_object_mut()
        .ok_or_else(|| format!("{} messaging must be a JSON object", path.display()))?;
    mutate(messaging)?;
    crate::intercom::config::write_json(&path, &root)
}

pub fn join(
    config: &Config,
    token: &str,
    name: Option<&str>,
    now_ms: u64,
) -> Result<CommandOutput, String> {
    join_with_home(None, config, token, name, now_ms)
}

pub fn join_with_home(
    home: Option<&Path>,
    config: &Config,
    token: &str,
    name: Option<&str>,
    now_ms: u64,
) -> Result<CommandOutput, String> {
    match load_mesh(&identity_dir(config)) {
        MeshIdentity::Absent => {}
        MeshIdentity::Corrupt(reason) => return Err(format!("corrupt: {reason}")),
        MeshIdentity::Ready(_) => return Err("already in a mesh".into()),
    }
    let token = if token == "-" {
        let mut body = String::new();
        std::io::stdin()
            .read_to_string(&mut body)
            .map_err(|error| error.to_string())?;
        body.trim().to_string()
    } else if token.is_empty() {
        #[cfg(unix)]
        {
            use std::io::IsTerminal;
            if std::io::stdin().is_terminal() {
                eprint!("Invite token: ");
                let mut line = String::new();
                std::io::stdin()
                    .read_line(&mut line)
                    .map_err(|error| error.to_string())?;
                line.trim().to_string()
            } else {
                let mut body = String::new();
                std::io::stdin()
                    .read_to_string(&mut body)
                    .map_err(|error| error.to_string())?;
                body.trim().to_string()
            }
        }
        #[cfg(not(unix))]
        {
            String::new()
        }
    } else {
        token.to_string()
    };
    if token.is_empty() {
        return Err(
            "invite token is required (pass '-' to read stdin, or run without args on a TTY)"
                .into(),
        );
    }
    let name = name
        .map(str::to_string)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| config.default_device_name());
    let joined = join_local(&identity_dir(config), &token, &name, now_ms)
        .map_err(|error| error.to_string())?;
    let hints = parse_invite_hints(&joined.peers);
    // An invite is text from the machine that made it. What it lists is
    // recorded only where it is an address this machine can dial.
    let undialable = hints.peers.iter().filter(|peer| !super::peers::dialable(&peer.address)).count();
    for peer in &hints.peers {
        let _ = super::peers::upsert_peer_addr(
            &config.state_dir,
            &peer.key,
            &peer.name,
            &peer.address,
            "invite",
            now_ms,
        );
    }
    let mut relay_saved = false;
    if let (Some(home), Some((url, pin))) = (home, &hints.relay) {
        if config.relay.is_none() {
            let url = url.clone();
            let pin = pin.clone();
            if update_config_messaging(home, |messaging| {
                if !messaging.contains_key("relay") {
                    let mut relay = json!({ "url": url, "key": pin });
                    if let Some(transport) = &hints.relay_transport {
                        if transport != "rpk" {
                            relay["transport"] = json!(transport);
                        }
                        if transport == "ohttp" {
                            if let Some(r) = &hints.relay_ohttp_relay {
                                relay["ohttpRelay"] = json!(r);
                            }
                            if let Some(g) = &hints.relay_ohttp_gateway {
                                relay["ohttpGateway"] = json!(g);
                            }
                            if let Some(mode) = &hints.relay_ohttp_streaming {
                                relay["ohttpStreaming"] = json!(mode);
                            }
                        }
                    }
                    messaging.insert("relay".into(), relay);
                }
                Ok(())
            })
            .is_ok()
            {
                relay_saved = true;
            }
        }
    }
    let mut summary = format!(
        "joined mesh {} as {}",
        fingerprint(&joined.root_spki),
        fingerprint(joined.device.spki())
    );
    if hints.peers.len() > undialable {
        summary.push_str(&format!(
            "\nrecorded {} peer address(es) from invite",
            hints.peers.len() - undialable
        ));
    }
    if relay_saved {
        summary.push_str("\nconfigured relay from invite");
    }
    let mut output = CommandOutput::line(summary);
    if undialable > 0 {
        let (what, were) = if undialable == 1 { ("address", "it was") } else { ("addresses", "they were") };
        output.stderr = format!(
            "note: the invite lists {undialable} {what} that this machine cannot dial; {were} not recorded"
        );
    }
    Ok(output)
}

pub fn status(config: &Config, json: bool) -> Result<CommandOutput, String> {
    let identity = match load_mesh(&identity_dir(config)) {
        MeshIdentity::Absent => {
            return if json {
                Ok(CommandOutput::line(
                    serde_json::to_string(&json!({"mesh":null})).expect("static json"),
                ))
            } else {
                Ok(CommandOutput::line("not in a mesh"))
            };
        }
        MeshIdentity::Corrupt(reason) => {
            return if json {
                Ok(CommandOutput::line(
                    serde_json::to_string(&json!({"state":"corrupt","reason":reason}))
                        .expect("static json"),
                ))
            } else {
                Err(format!("corrupt: {reason}"))
            };
        }
        MeshIdentity::Ready(loaded) => loaded,
    };
    let mesh = fingerprint(&identity.root_spki);
    let device = fingerprint(identity.device.spki());
    let kind = match identity.kind {
        super::identity::CredentialKind::Member => "member",
        super::identity::CredentialKind::First => "first",
    };
    let listen = config.effective_mesh_listen();
    let peers: Vec<serde_json::Value> = config
        .mesh
        .as_ref()
        .map(|mesh| {
            mesh.peers
                .iter()
                .map(|peer| json!({"address": peer.address, "key": peer.key}))
                .collect()
        })
        .unwrap_or_default();
    if json {
        return Ok(CommandOutput::line(
            serde_json::to_string(&json!({
                "mesh": mesh,
                "device": device,
                "name": identity.name,
                "kind": kind,
                "notAfter": identity.not_after,
                "root": identity.root.is_some(),
                "listen": listen,
                "peers": peers,
            }))
            .expect("status json"),
        ));
    }
    let mut lines = vec![
        format!("mesh {mesh}"),
        format!("device {device} ({})", identity.name),
        format!("credential {kind} expires {}", identity.not_after),
        format!(
            "root {}",
            if identity.root.is_some() { "yes" } else { "no" }
        ),
        format!(
            "listen {}",
            if listen.is_empty() { "(none)" } else { listen }
        ),
    ];
    if peers.is_empty() {
        lines.push("peers (none)".into());
    } else if let Some(mesh) = &config.mesh {
        for peer in &mesh.peers {
            let key = if peer.key.is_empty() {
                "unpinned"
            } else {
                &peer.key
            };
            lines.push(format!("peer {} {key}", peer.address));
        }
    }
    Ok(CommandOutput::line(lines.join("\n")))
}

pub fn export_root(
    config: &Config,
    path: &str,
    passphrase: &str,
    demote: bool,
    now_ms: u64,
) -> Result<CommandOutput, String> {
    if demote && path == "-" {
        return Err(
            "cannot --demote when exporting backup to stdout ('-'); write to a file first".into(),
        );
    }
    let dir = identity_dir(config);
    let transfer_guard = if demote {
        Some(super::identity::begin_root_transfer(&dir).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let loaded = ready(config)?;
    let root = require_root(&loaded)?;
    if passphrase.chars().count() < 12 {
        return Err("passphrase must be at least 12 characters".into());
    }
    let backup = root
        .export_root(passphrase)
        .map_err(|error| error.to_string())?;
    let secret = backup.expose_secret();
    if path == "-" {
        return Ok(CommandOutput::secret(secret.to_string()));
    }
    write_backup_outside_identity(&dir, Path::new(path), secret.as_bytes())?;
    if let Some(guard) = transfer_guard.as_ref() {
        super::identity::demote_root_with_guard(&dir, guard, now_ms, DEFAULT_MEMBER_VALIDITY_MS)
            .map_err(|e| e.to_string())?;
        return Ok(CommandOutput::line(format!(
            "wrote {path} and demoted local root"
        )));
    }
    Ok(CommandOutput::line(format!("wrote {path}")))
}

pub fn demote_root(config: &Config, yes: bool, now_ms: u64) -> Result<CommandOutput, String> {
    if !yes {
        return Err(
            "refusing to demote mesh root without --yes; make sure another node holds the root first"
                .into(),
        );
    }
    let loaded = ready(config)?;
    require_root(&loaded)?;
    super::identity::demote_root(&identity_dir(config), now_ms, DEFAULT_MEMBER_VALIDITY_MS)
        .map_err(|e| e.to_string())?;
    Ok(CommandOutput::line(format!(
        "demoted root for mesh {}",
        fingerprint(&loaded.root_spki)
    )))
}

pub fn guard_import_sources(path: &str, passphrase_file: bool) -> Result<(), String> {
    if path == "-" && !passphrase_file {
        return Err("cannot read backup and passphrase from stdin; use --passphrase-file".into());
    }
    Ok(())
}

pub fn import_root(
    config: &Config,
    path: &str,
    passphrase: &str,
    now_ms: u64,
) -> Result<CommandOutput, String> {
    if passphrase.is_empty() {
        return Err("passphrase is required".into());
    }
    let body = if path == "-" {
        let mut body = String::new();
        std::io::stdin()
            .read_to_string(&mut body)
            .map_err(|error| error.to_string())?;
        body
    } else {
        std::fs::read_to_string(path).map_err(|error| error.to_string())?
    };
    let backup = RootBackup::parse(body.trim());
    let name = config.default_device_name();
    let imported = restore_root(
        &identity_dir(config),
        &backup,
        passphrase,
        &name,
        now_ms,
        DEFAULT_MEMBER_VALIDITY_MS,
    )
    .map_err(|error| match error {
        super::identity::IdentityError::AlreadyInitialized => {
            "refusing to import over an existing root".into()
        }
        super::identity::IdentityError::WrongMesh => "refusing to import a different mesh".into(),
        super::identity::IdentityError::InvalidPassphrase => "wrong passphrase".into(),
        super::identity::IdentityError::Malformed => "malformed backup".into(),
        other => other.to_string(),
    })?;
    Ok(CommandOutput::line(format!(
        "imported mesh {}",
        fingerprint(imported.root_spki())
    )))
}

pub fn pubkey(config: &Config, format: &str, out: Option<&Path>) -> Result<CommandOutput, String> {
    let loaded = ready(config)?;
    match format {
        "text" => {
            let encoded = encode_root_pubkey(&loaded.root_spki);
            if let Some(path) = out {
                std::fs::write(path, format!("{encoded}\n")).map_err(|e| e.to_string())?;
                return Ok(CommandOutput::line(format!("wrote {}", path.display())));
            }
            Ok(CommandOutput::line(encoded))
        }
        "hex" => {
            let encoded = hex_encode(&loaded.root_spki);
            if let Some(path) = out {
                std::fs::write(path, format!("{encoded}\n")).map_err(|e| e.to_string())?;
                return Ok(CommandOutput::line(format!("wrote {}", path.display())));
            }
            Ok(CommandOutput::line(encoded))
        }
        "der" => {
            let path = out.ok_or_else(|| "binary DER format requires --out <path>".to_string())?;
            std::fs::write(path, &loaded.root_spki).map_err(|e| e.to_string())?;
            Ok(CommandOutput::line(format!("wrote {}", path.display())))
        }
        other => Err(format!("unknown format {other:?}; expected text, hex, or der")),
    }
}

/// Changes only the URL of the configured relay, in the form its transport
/// requires.
pub fn set_relay_url(
    messaging: &mut serde_json::Map<String, serde_json::Value>,
    raw: &str,
) -> Result<(), String> {
    let relay = messaging
        .entry("relay")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("messaging.relay must be a JSON object")?;
    let transport = relay
        .get("transport")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("rpk");
    let url = normalize_relay_url_for(raw, transport)?;
    relay.insert("url".into(), json!(url));
    Ok(())
}

fn normalize_relay_url_for(raw: &str, transport: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("relay URL is required (e.g. wss://relay.example.com:7443)".into());
    }
    let is_ohttp = transport == "ohttp";
    let expected_scheme = if is_ohttp { "https" } else { "wss" };
    let expected_path = if is_ohttp { "/relay/v2" } else { "/relay/v1" };
    let with_scheme = if trimmed.contains("://") {
        let mut s = trimmed.to_string();
        if !is_ohttp && s.starts_with("https://") {
            s = format!("wss://{}", s.trim_start_matches("https://"));
        }
        s
    } else {
        format!("{expected_scheme}://{trimmed}")
    };
    let mut url = reqwest::Url::parse(&with_scheme)
        .map_err(|e| format!("invalid relay URL {raw:?}: {e}"))?;
    if url.scheme() != expected_scheme {
        return Err(format!(
            "relay URL must use {expected_scheme}:// (got {}://)",
            url.scheme()
        ));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(format!("relay URL {raw:?} is missing a host"));
    }
    if url.port_or_known_default().is_none_or(|p| p == 0) {
        return Err(format!("relay URL {raw:?} must have a nonzero port"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("relay URL must not contain credentials".into());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("relay URL must not contain query parameters or fragments".into());
    }
    if url.path().is_empty() || url.path() == "/" {
        url.set_path(expected_path);
    } else if url.path() != expected_path {
        return Err(format!(
            "relay URL path must be {expected_path} (got {:?})",
            url.path()
        ));
    }
    Ok(url.into())
}

fn validate_https_option(label: &str, raw: &str) -> Result<String, String> {
    let url =
        reqwest::Url::parse(raw.trim()).map_err(|e| format!("invalid {label} URL {raw:?}: {e}"))?;
    if url.scheme() != "https"
        || url.host_str().is_none_or(str::is_empty)
        || url.port_or_known_default().is_none_or(|p| p == 0)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(format!(
            "{label} URL must be a clean https:// URL without credentials or fragments"
        ));
    }
    Ok(url.into())
}

pub fn relay_set(
    home: &Path,
    raw_url: &str,
    pin: &str,
    transport: Option<&str>,
    ohttp_relay: Option<&str>,
    ohttp_gateway: Option<&str>,
    ohttp_streaming: Option<&str>,
) -> Result<CommandOutput, String> {
    let transport = transport.unwrap_or("rpk");
    if !matches!(transport, "rpk" | "https" | "ohttp") {
        return Err("relay --transport must be rpk, https, or ohttp".into());
    }
    let url = normalize_relay_url_for(raw_url, transport)?;
    let pin = pin.trim().to_ascii_lowercase();
    if !is_fingerprint(&pin) {
        return Err("relay --pin must be a 64-character hex SHA-256 SPKI fingerprint".into());
    }
    let mut relay = json!({ "url": url, "key": pin });
    if transport != "rpk" {
        relay["transport"] = json!(transport);
    }
    if transport == "ohttp" {
        let r = ohttp_relay
            .ok_or("--ohttp-relay <https://...> is required when --transport ohttp")?;
        relay["ohttpRelay"] = json!(validate_https_option("--ohttp-relay", r)?);
        if let Some(g) = ohttp_gateway {
            relay["ohttpGateway"] = json!(validate_https_option("--ohttp-gateway", g)?);
        }
        if let Some(s) = ohttp_streaming {
            if !matches!(s, "auto" | "chunked" | "poll") {
                return Err("--ohttp-streaming must be auto, chunked, or poll".into());
            }
            relay["ohttpStreaming"] = json!(s);
        }
    } else if ohttp_relay.is_some() || ohttp_gateway.is_some() || ohttp_streaming.is_some() {
        return Err(
            "--ohttp-relay/--ohttp-gateway/--ohttp-streaming are only valid with --transport ohttp"
                .into(),
        );
    }
    update_config_messaging(home, |messaging| {
        messaging.insert("relay".into(), relay);
        Ok(())
    })?;
    Ok(CommandOutput::line(format!(
        "configured relay {url} (pin {pin}, transport {transport})"
    )))
}

pub fn relay_clear(home: &Path) -> Result<CommandOutput, String> {
    update_config_messaging(home, |messaging| {
        messaging.remove("relay");
        Ok(())
    })?;
    Ok(CommandOutput::line("cleared relay configuration"))
}

pub fn revoke(
    config: &Config,
    device: Option<&str>,
    invite: Option<&str>,
) -> Result<CommandOutput, String> {
    let loaded = ready(config)?;
    require_root(&loaded)?;
    let mut authority =
        RootAuthority::load(&identity_dir(config)).map_err(|error| error.to_string())?;
    if let Some(invite_id) = invite {
        authority
            .revoke_invite(&invite_id.to_ascii_lowercase())
            .map_err(|error| error.to_string())?;
        return Ok(CommandOutput::line(format!("revoked invite {invite_id}")));
    }
    let device = device.ok_or_else(|| "device name, fingerprint, or --invite is required".to_string())?;
    let wanted = authority.resolve_member_fingerprint(device)?;
    if wanted == fingerprint(loaded.device.spki()) {
        return Err("refusing to revoke this machine's device".into());
    }
    authority
        .revoke_fingerprint(&wanted)
        .map_err(|error| error.to_string())?;
    // The daemon dials no revoked device, so the record is of no more use.
    let mut output = CommandOutput::line(format!("revoked {wanted}"));
    if let Err(error) = super::peers::forget_device(&config.state_dir, &wanted) {
        output.stderr = format!("its addresses stay in the peer book, which could not be changed: {error}");
    }
    Ok(output)
}

/// Give a device another name in the root's registry. `device` is a member
/// name or a fingerprint; `None` is this machine. Only the root can do it:
/// the name is part of the credential the root signs, and its daemon issues
/// the device one under the new name.
pub fn rename(config: &Config, device: Option<&str>, name: &str) -> Result<CommandOutput, String> {
    use super::transport::{sanitise_label, sanitise_peer_name};
    let loaded = ready(config)?;
    if let Some(fault) = super::identity::device_name_fault(name) {
        return Err(fault.into());
    }
    let label = sanitise_label(name);
    if label.is_empty() {
        return Err("device name must not be empty".into());
    }
    let own = fingerprint(loaded.device.spki());
    if loaded.root.is_none() {
        // The command is printed to be run as it stands: each argument as
        // one word of a POSIX shell, without control characters, which the
        // name has none of, and after `--` when one of them would otherwise
        // be read as an option.
        let device: String = device.map_or_else(
            || own[..12].to_string(),
            |device| device.chars().filter(|ch| !ch.is_control()).collect(),
        );
        let dashes = if device.starts_with('-') || name.starts_with('-') { "-- " } else { "" };
        return Err(format!(
            "this machine is not the mesh root; run this on the root machine{}: pi-famulus mesh rename {dashes}{} {}",
            inviter(config, &loaded),
            shell_word(&device),
            shell_word(name),
        ));
    }
    let mut authority =
        RootAuthority::load(&identity_dir(config)).map_err(|error| error.to_string())?;
    let (renamed, former) = authority.rename_member(device.unwrap_or(&own), name)?;
    // The former name may be one an earlier version stored as it came: it
    // is printed without anything that could redraw the terminal.
    let mut output = CommandOutput::line(format!(
        "renamed {} from {} to {name}",
        &renamed[..12],
        sanitise_peer_name(&former),
    ));
    // A name another device has is accepted, as it is when a device joins.
    // The note says how the two are told apart, and compares names the way
    // `--machine` does.
    let fold = crate::intercom::cli::fold_machine_name;
    let alike: Vec<String> = authority
        .list()
        .iter()
        .filter(|member| fingerprint(&member.spki) != renamed)
        .map(|member| sanitise_label(&member.name))
        .filter(|other| fold(other) == fold(&label))
        .collect();
    if alike.contains(&label) {
        output.stderr = format!(
            "note: another device is also named {label}; a machine linked to both shows each as {label}#<first 8 characters of its fingerprint>, and on either of the two `--machine {label}` selects the other"
        );
    } else if let Some(other) = alike.first() {
        output.stderr = format!(
            "note: another device is named {other}; `--machine` ignores case and one trailing .local, so only the exact spelling tells the two apart"
        );
    }
    Ok(output)
}

/// `arg` as one word of a POSIX shell command line.
fn shell_word(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'));
    if plain {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

/// ` (<name>, which invited this machine)`: the device whose invite this
/// machine joined with, which was the root then. Empty when the invite named
/// no device.
fn inviter(config: &Config, loaded: &LoadedMesh) -> String {
    let hints = parse_invite_hints(&loaded.invite_peers);
    let Some(peer) = hints.peers.iter().find(|peer| !peer.key.is_empty()) else {
        return String::new();
    };
    // The record of a peer follows its renames; the invite does not.
    let book = super::peers::load_peers(&config.state_dir);
    let name = book
        .peers
        .iter()
        .find(|recorded| recorded.fingerprint == peer.key)
        .map(|recorded| recorded.name.as_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(&peer.name);
    let name = super::transport::sanitise_peer_name(name);
    if name.is_empty() {
        String::new()
    } else {
        format!(" ({name}, which invited this machine)")
    }
}

pub fn peers_ls(config: &Config, as_json: bool) -> Result<CommandOutput, String> {
    let book = super::peers::load_peers(&config.state_dir);
    let configured = config
        .mesh
        .as_ref()
        .map(|m| m.peers.as_slice())
        .unwrap_or(&[]);
    if as_json {
        return Ok(CommandOutput::line(
            json!({
                "configured": configured,
                "recorded": book.peers,
            })
            .to_string(),
        ));
    }
    let mut lines = Vec::new();
    if configured.is_empty() && book.peers.is_empty() {
        lines.push("no configured or recorded mesh peers".to_string());
    } else {
        for peer in configured {
            // The start of the device's fingerprint, here and for a recorded
            // peer. A key written as a public key begins alike for every device.
            let fp = if peer.key.is_empty() {
                "auto".to_string()
            } else {
                super::peers::device_fingerprint(&peer.key).chars().take(12).collect()
            };
            lines.push(format!("configured  {:<30}  fp={}", peer.address, fp));
        }
        for peer in &book.peers {
            let fp: String = super::peers::device_fingerprint(&peer.fingerprint).chars().take(12).collect();
            // A recorded name and address are what an invite or another
            // machine supplied: they are printed without anything that could
            // redraw the terminal.
            let printable = |text: &str| text.chars().filter(|ch| !ch.is_control()).collect::<String>();
            let name = super::transport::sanitise_peer_name(&peer.name);
            let addrs: Vec<String> = peer
                .addresses
                .iter()
                .map(|a| format!("{} ({})", printable(&a.addr), a.source))
                .collect();
            lines.push(format!(
                "recorded    {:<16}  fp={}  addrs={}",
                if name.is_empty() { "-" } else { &name },
                fp,
                if addrs.is_empty() {
                    "-".into()
                } else {
                    addrs.join(", ")
                }
            ));
        }
    }
    Ok(CommandOutput::line(lines.join("\n")))
}

pub fn peers_add(home: &Path, addr: &str) -> Result<CommandOutput, String> {
    let addr = addr.trim();
    if !super::peers::dialable(addr) {
        return Err(format!("invalid peer address {addr:?}; expected host:port"));
    }
    let mut added = false;
    update_config_messaging(home, |messaging| {
        let mesh = messaging
            .entry("mesh")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| "messaging.mesh must be a JSON object".to_string())?;
        let peers = mesh
            .entry("peers")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| "messaging.mesh.peers must be a JSON array".to_string())?;
        let already = peers.iter().any(|entry| {
            entry.as_str() == Some(addr)
                || entry.get("address").and_then(|v| v.as_str()) == Some(addr)
        });
        if !already {
            peers.push(json!({ "address": addr }));
            added = true;
        }
        Ok(())
    })?;
    if added {
        Ok(CommandOutput::line(format!("added peer {addr}")))
    } else {
        Ok(CommandOutput::line(format!("peer {addr} already configured")))
    }
}

pub fn peers_rm(home: &Path, config: &Config, addr: &str) -> Result<CommandOutput, String> {
    let addr = addr.trim();
    if addr.is_empty() {
        return Err("peer address is required".into());
    }
    let mut removed = false;
    update_config_messaging(home, |messaging| {
        if let Some(peers) = messaging
            .get_mut("mesh")
            .and_then(|m| m.as_object_mut())
            .and_then(|m| m.get_mut("peers"))
            .and_then(|p| p.as_array_mut())
        {
            let before = peers.len();
            peers.retain(|entry| {
                entry.as_str() != Some(addr)
                    && entry.get("address").and_then(|v| v.as_str()) != Some(addr)
            });
            removed = peers.len() < before;
        }
        Ok(())
    })?;
    // The record that lists the address is forgotten, with all its
    // addresses, or the device whose last link came from that IP. When the
    // peer book could not be changed, that is the answer, and not that
    // nothing was found or that the peer is gone.
    match super::peers::remove_peer(&config.state_dir, addr) {
        Ok(forgotten) => removed |= forgotten,
        Err(error) if !removed => {
            return Err(format!("peer {addr} was not forgotten: the peer book could not be changed: {error}"));
        }
        Err(error) => {
            return Err(format!(
                "peer {addr} was removed from the configuration, but the peer book could not be changed: {error}; \
                 if the address is recorded there, it can still be dialled"
            ));
        }
    }
    if removed {
        Ok(CommandOutput::line(format!("removed peer {addr}")))
    } else {
        Err(format!("peer {addr:?} not found in config or peer book"))
    }
}

pub fn leave(
    config: &Config,
    yes: bool,
    forget_root: bool,
    force: bool,
) -> Result<CommandOutput, String> {
    if !yes {
        return Err("refusing to leave without --yes".into());
    }
    let dir = identity_dir(config);
    if !dir.try_exists().map_err(|error| error.to_string())? {
        return Err("not in a mesh".into());
    }
    let lock = RegistryLock::acquire(&dir).map_err(|error| error.to_string())?;
    let has_root = root_key_present(&dir);
    if has_root && !forget_root {
        return Err("refusing to forget the mesh root without --forget-root".into());
    }
    let identity = load_mesh(&dir);
    match identity {
        MeshIdentity::Absent
            if !force || !dir.try_exists().map_err(|error| error.to_string())? =>
        {
            return Err("not in a mesh".into());
        }
        MeshIdentity::Corrupt(_) if !force => {
            return Err("corrupt mesh identity; pass --force to remove it".into());
        }
        MeshIdentity::Absent | MeshIdentity::Ready(_) | MeshIdentity::Corrupt(_) => {}
    }
    // The root key is deleted, as `--forget-root` asks, and so is a directory
    // without an identity: it must not take the place of one that was kept.
    if has_root || matches!(identity, MeshIdentity::Absent) {
        forget_mesh(&dir, &lock).map_err(|error| error.to_string())?;
        return Ok(CommandOutput::line("left mesh"));
    }
    let kept = set_mesh_aside(&dir, &lock, crate::proto::now_ms()).map_err(|error| error.to_string())?;
    Ok(CommandOutput::line(format!(
        "left mesh; the identity is kept in {} until the next `mesh leave`",
        kept.display()
    )))
}

fn write_backup_outside_identity(identity: &Path, dest: &Path, bytes: &[u8]) -> Result<(), String> {
    if dest
        .symlink_metadata()
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err("refusing to write a root backup over a symbolic link".into());
    }
    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = parent.canonicalize().map_err(|error| error.to_string())?;
    let identity = identity
        .canonicalize()
        .unwrap_or_else(|_| identity.to_path_buf());
    if parent == identity || parent.starts_with(&identity) {
        return Err("refusing to write a root backup into the identity directory".into());
    }
    let tmp = parent.join(format!(".mesh-backup-{}.tmp", uuid::Uuid::new_v4()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        let mut file = options.open(&tmp).map_err(|error| error.to_string())?;
        std::io::Write::write_all(&mut file, bytes).map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| error.to_string())?;
    }
    #[cfg(not(unix))]
    std::fs::write(&tmp, bytes).map_err(|error| error.to_string())?;
    if let Err(error) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::identity::load_mesh;
    use super::*;
    use crate::intercom::config::{MeshConfig, MeshPeer};

    fn config_at(dir: &Path) -> Config {
        Config {
            state_dir: dir.to_path_buf(),
            name: "node".into(),
            ..Config::default()
        }
    }

    fn temp(label: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "pi-famulus-mesh-cmd-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    /// The addresses a machine records when it joins with an invite that a
    /// root with this `mesh.listen` made, sorted, and what making the invite
    /// said on stderr.
    fn invited_to(listen: &str) -> (Vec<String>, String) {
        let (home, joiner) = (temp("invite-listen"), temp("invite-listen-joiner"));
        let mut cfg = config_at(&home);
        cfg.mesh = Some(MeshConfig { listen: Some(listen.into()), ..Default::default() });
        create(&cfg, Some("rooty"), 1_000).unwrap();
        let made = invite(&cfg, Some("1h"), false, 1_000).unwrap();
        join(&config_at(&joiner), &made.stdout, Some("leaf"), 1_000).unwrap();
        let book = super::super::peers::load_peers(&joiner);
        for dir in [home, joiner] {
            std::fs::remove_dir_all(dir).unwrap();
        }
        let mut recorded: Vec<String> = book.peers.into_iter().flat_map(|peer| peer.addresses).map(|at| at.addr).collect();
        recorded.sort();
        (recorded, made.stderr)
    }

    /// An invite is made by a process that has no listener. It carries what
    /// the listener for `mesh.listen` is told as: for a name that leads to a
    /// wildcard, as `0` does, the addresses of the machine and not the name.
    /// A name is carried as it is written, and the address it leads to only
    /// if another machine can reach it, which a loopback address is not.
    #[test]
    fn an_invite_carries_the_addresses_a_listener_for_mesh_listen_is_told_as() {
        // The machine this test runs on may have no address to tell: it is
        // given two.
        let given = ["192.168.50.5", "fd12:3456:789a::5"].map(|ip| ip.parse().unwrap()).to_vec();
        super::super::net::TEST_LOCAL_IPS.set(Some(given));
        assert_eq!(invited_to("localhost:7447").0, ["localhost:7447"]);
        #[cfg(unix)]
        assert_eq!(invited_to("0:7447").0, ["192.168.50.5:7447"]);
    }

    /// A name that does not resolve where the invite is made is carried as it
    /// is written, for the machine that joins to resolve, and `mesh invite`
    /// says so.
    #[test]
    fn an_invite_carries_a_name_that_does_not_resolve_here_as_written() {
        let listen = "no-such-host.invalid:7447";
        if super::super::net::would_bind(listen).is_some() {
            eprintln!("skipped: the resolver of this machine answers for {listen}");
            return;
        }
        let (recorded, stderr) = invited_to(listen);
        assert_eq!(recorded, [listen]);
        assert!(stderr.contains("no-such-host.invalid did not resolve on this machine"), "{stderr}");
        // A name without a port names no listener.
        assert!(invited_to("no-such-host.invalid:0").0.is_empty());
    }

    #[test]
    fn invite_ttl_is_capped_at_twenty_four_hours() {
        let home = temp("ttl-cap");
        let cfg = config_at(&home);
        let now = 1_000_000;
        create(&cfg, None, now).unwrap();
        assert!(invite(&cfg, Some("24h"), false, now).is_ok());
        assert_eq!(
            invite(&cfg, Some("86400001ms"), false, now).unwrap_err(),
            "invite TTL must not exceed 24h"
        );
    }

    #[test]
    fn mesh_commands_cover_happy_paths_refusals_and_redaction() {
        let now = 1_000_000;
        let root_dir = temp("root");
        let root_cfg = config_at(&root_dir);
        assert_eq!(status(&root_cfg, false).unwrap().stdout, "not in a mesh");
        let created = create(&root_cfg, Some("rooty"), now).unwrap();
        assert!(created.stdout.starts_with("created mesh "));
        assert!(!created.stdout.contains("pk8"));
        assert_eq!(
            create(&root_cfg, None, now).unwrap_err(),
            "already in a mesh"
        );

        let invited = invite(&root_cfg, Some("1h"), false, now).unwrap();
        assert!(invited.secret);
        assert!(invited.stdout.starts_with("pi-mesh-invite-v1."));
        let token = invited.stdout.clone();

        let member_dir = temp("member");
        let member_cfg = config_at(&member_dir);
        assert_eq!(
            invite(&member_cfg, None, false, now).unwrap_err(),
            "not in a mesh"
        );
        join(&member_cfg, &token, Some("leaf"), now).unwrap();
        assert_eq!(
            join(&member_cfg, &token, None, now).unwrap_err(),
            "already in a mesh"
        );
        assert_eq!(
            invite(&member_cfg, None, false, now).unwrap_err(),
            "this machine is not the mesh root"
        );
        assert_eq!(
            join(&config_at(&temp("bad")), "not-a-token", None, now).unwrap_err(),
            super::super::identity::IdentityError::Malformed.to_string()
        );

        let expired = invite(&root_cfg, Some("1ms"), false, now).unwrap();
        assert_eq!(
            join(
                &config_at(&temp("expired")),
                &expired.stdout,
                Some("late"),
                now + 60_000
            )
            .unwrap_err(),
            super::super::identity::IdentityError::InviteExpired.to_string()
        );

        let text = status(&root_cfg, false).unwrap().stdout;
        assert!(text.contains("root yes"));
        assert!(text.contains("credential member"));
        let report = status(&root_cfg, true).unwrap().stdout;
        assert!(report.contains("\"root\":true"));
        assert!(!report.contains(&token));
        assert!(!text.contains(&token));

        let backup_dir = temp("backup");
        let backup_path = backup_dir.join("root.backup");
        export_root(&root_cfg, backup_path.to_str().unwrap(), "correct horse", false, now).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&backup_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let restore_dir = temp("restore");
        let restore_cfg = config_at(&restore_dir);
        let imported = import_root(
            &restore_cfg,
            backup_path.to_str().unwrap(),
            "correct horse",
            now,
        )
        .unwrap();
        let original_mesh = status(&root_cfg, true).unwrap().stdout;
        let mesh_id = serde_json::from_str::<serde_json::Value>(&original_mesh).unwrap()["mesh"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(imported.stdout.contains(&mesh_id));

        let MeshIdentity::Ready(member) = load_mesh(&member_dir.join("mesh")) else {
            panic!("member missing");
        };
        let mut root_authority = RootAuthority::load(&root_dir.join("mesh")).unwrap();
        root_authority
            .admit_first(
                member.presentation.as_bytes(),
                member.device.spki(),
                now,
                86_400_000,
            )
            .unwrap();
        let member_fp = fingerprint(member.device.spki());
        revoke(&root_cfg, Some(&member_fp), None).unwrap();
        assert_eq!(
            leave(&member_cfg, false, false, false).unwrap_err(),
            "refusing to leave without --yes"
        );
        assert_eq!(
            leave(&root_cfg, true, false, false).unwrap_err(),
            "refusing to forget the mesh root without --forget-root"
        );
        leave(&member_cfg, true, false, false).unwrap();
        assert!(matches!(
            load_mesh(&member_dir.join("mesh")),
            MeshIdentity::Absent
        ));
        leave(&root_cfg, true, true, false).unwrap();
        assert!(matches!(
            load_mesh(&root_dir.join("mesh")),
            MeshIdentity::Absent
        ));

        let mut with_mesh = root_cfg.clone();
        with_mesh.mesh = Some(MeshConfig {
            listen: Some("127.0.0.1:7443".into()),
            peers: vec![MeshPeer {
                address: "192.0.2.9:9".into(),
                key: String::new(),
            }],
            ..MeshConfig::default()
        });
        create(&with_mesh, Some("again"), now).unwrap();
        let shown = status(&with_mesh, false).unwrap().stdout;
        assert!(shown.contains("listen 127.0.0.1:7443"));
        assert!(shown.contains("unpinned"));
    }

    #[test]
    fn create_join_import_succeed_when_statedir_already_has_device_files() {
        let now = 2_000_000;
        let home = temp("used-home");
        std::fs::write(home.join("device.json"), b"{\"keep\":true}").unwrap();
        std::fs::write(home.join("mcp.token"), b"secret-token\n").unwrap();
        let device_before = std::fs::read(home.join("device.json")).unwrap();
        let mcp_before = std::fs::read(home.join("mcp.token")).unwrap();
        let cfg = config_at(&home);
        create(&cfg, Some("rooty"), now).unwrap();
        let token = invite(&cfg, Some("1h"), false, now).unwrap().stdout;
        let joiner_home = temp("used-join");
        std::fs::write(joiner_home.join("device.json"), b"{\"keep\":true}").unwrap();
        std::fs::write(joiner_home.join("mcp.token"), b"secret-token\n").unwrap();
        let join_device = std::fs::read(joiner_home.join("device.json")).unwrap();
        join(&config_at(&joiner_home), &token, Some("leaf"), now).unwrap();
        assert_eq!(
            std::fs::read(joiner_home.join("device.json")).unwrap(),
            join_device
        );
        let backup_dir = temp("used-bak");
        let backup = backup_dir.join("root.backup");
        export_root(&cfg, backup.to_str().unwrap(), "twelve chars!!", false, now).unwrap();
        let import_home = temp("used-import");
        std::fs::write(import_home.join("device.json"), b"{\"keep\":true}").unwrap();
        std::fs::write(import_home.join("mcp.token"), b"secret-token\n").unwrap();
        let import_device = std::fs::read(import_home.join("device.json")).unwrap();
        import_root(
            &config_at(&import_home),
            backup.to_str().unwrap(),
            "twelve chars!!",
            now,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(home.join("device.json")).unwrap(),
            device_before
        );
        assert_eq!(std::fs::read(home.join("mcp.token")).unwrap(), mcp_before);
        assert_eq!(
            std::fs::read(import_home.join("device.json")).unwrap(),
            import_device
        );
        assert!(matches!(
            load_mesh(&home.join("mesh")),
            MeshIdentity::Ready(_)
        ));
    }

    #[test]
    fn import_root_provisions_a_ready_root_and_attaches_to_same_mesh_members() {
        let now = 3_000_000;
        let a = config_at(&temp("a"));
        create(&a, Some("alpha"), now).unwrap();
        let backup_dir = temp("bak");
        let backup = backup_dir.join("root.backup");
        export_root(&a, backup.to_str().unwrap(), "twelve chars!!", false, now).unwrap();
        let mesh = serde_json::from_str::<serde_json::Value>(&status(&a, true).unwrap().stdout)
            .unwrap()["mesh"]
            .as_str()
            .unwrap()
            .to_string();

        let b = config_at(&temp("b"));
        let imported = import_root(&b, backup.to_str().unwrap(), "twelve chars!!", now).unwrap();
        assert!(!imported.stdout.contains("twelve chars!!"), "{imported:?}");
        assert!(!imported.stderr.contains("twelve chars!!"), "{imported:?}");
        assert!(!format!("{imported:?}").contains("twelve chars!!"));
        let MeshIdentity::Ready(loaded) = load_mesh(&b.state_dir.join("mesh")) else {
            panic!("import did not yield Ready");
        };
        assert!(loaded.root.is_some());
        assert_eq!(fingerprint(&loaded.root_spki), mesh);
        let restored_fp = fingerprint(loaded.device.spki());
        assert!(
            loaded
                .root
                .as_ref()
                .unwrap()
                .list()
                .iter()
                .any(|member| fingerprint(&member.spki) == restored_fp),
            "restored machine missing from registry"
        );
        let from_b = invite(&b, Some("1h"), false, now).unwrap();
        let d = config_at(&temp("d"));
        join(&d, &from_b.stdout, Some("delta"), now).unwrap();
        let MeshIdentity::Ready(newcomer) = load_mesh(&d.state_dir.join("mesh")) else {
            panic!("join after restore failed");
        };
        let mut restored_root = RootAuthority::load(&b.state_dir.join("mesh")).unwrap();
        restored_root
            .admit_first(
                newcomer.presentation.as_bytes(),
                newcomer.device.spki(),
                now,
                86_400_000,
            )
            .unwrap();

        let token = invite(&a, Some("1h"), false, now).unwrap().stdout;
        let c = config_at(&temp("c"));
        join(&c, &token, Some("leaf"), now).unwrap();
        match load_mesh(&c.state_dir.join("mesh")) {
            MeshIdentity::Ready(loaded) => assert!(loaded.root.is_none()),
            other => panic!("expected member without root, got {other:?}"),
        }
        import_root(&c, backup.to_str().unwrap(), "twelve chars!!", now)
            .unwrap_or_else(|error| panic!("attach {error}"));
        let MeshIdentity::Ready(member) = load_mesh(&c.state_dir.join("mesh")) else {
            panic!("attach failed");
        };
        assert!(member.root.is_some());
        assert_eq!(member.name, "leaf");
        assert_eq!(member.kind, super::super::identity::CredentialKind::Member);
        member
            .root
            .unwrap()
            .issue_for(member.device.spki(), now + 1, 86_400_000)
            .expect("restored root can renew its own credential");

        let other = config_at(&temp("other"));
        create(&other, Some("omega"), now).unwrap();
        let snapshot = snapshot_dir(&other.state_dir);
        let err = import_root(&other, backup.to_str().unwrap(), "twelve chars!!", now).unwrap_err();
        assert!(err.contains("different mesh"), "{err}");
        assert!(!err.contains("twelve chars!!"), "{err}");
        assert_eq!(snapshot_dir(&other.state_dir), snapshot);
        assert!(import_root(&a, backup.to_str().unwrap(), "twelve chars!!", now).is_err());
        let junk = temp("junk").join("junk.backup");
        std::fs::write(&junk, b"not-a-backup").unwrap();
        assert_eq!(
            import_root(
                &config_at(&temp("bad-file")),
                junk.to_str().unwrap(),
                "twelve chars!!",
                now,
            )
            .unwrap_err(),
            "malformed backup"
        );
        let wrong = import_root(
            &config_at(&temp("wrong-pass")),
            backup.to_str().unwrap(),
            "wrong passphrase!!",
            now,
        )
        .unwrap_err();
        assert_eq!(wrong, "wrong passphrase");
        assert!(!wrong.contains("twelve chars!!"));
        assert!(!format!(
            "{:?}",
            export_root(&a, backup.to_str().unwrap(), "twelve chars!!", false, now).unwrap()
        )
        .contains("twelve chars!!"));
    }

    fn snapshot_dir(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut files = Vec::new();
        fn walk(base: &Path, dir: &Path, files: &mut Vec<(String, Vec<u8>)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                if path.is_dir() {
                    walk(base, &path, files);
                } else {
                    files.push((rel, std::fs::read(&path).unwrap()));
                }
            }
        }
        walk(dir, dir, &mut files);
        files.sort();
        files
    }

    #[test]
    fn leave_force_removes_a_mesh_directory_with_only_stray_files() {
        let home = temp("stray-mesh-files");
        let cfg = config_at(&home);
        let dir = home.join("mesh");
        std::fs::create_dir(&dir).unwrap();
        let stray = dir.join("orphaned.tmp");
        std::fs::write(&stray, b"stray").unwrap();

        assert_eq!(
            leave(&cfg, true, false, false).unwrap_err(),
            "not in a mesh"
        );
        assert!(stray.exists());
        assert_eq!(leave(&cfg, true, false, true).unwrap().stdout, "left mesh");
        assert!(!dir.exists());
        assert_eq!(
            leave(&cfg, true, false, false).unwrap_err(),
            "not in a mesh"
        );
        assert!(!dir.exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    fn device_in(dir: &Path) -> String {
        match load_mesh(dir) {
            MeshIdentity::Ready(loaded) => fingerprint(loaded.device.spki()),
            MeshIdentity::Absent => "absent".into(),
            MeshIdentity::Corrupt(reason) => reason.into(),
        }
    }

    #[test]
    fn a_member_that_left_can_join_again_or_take_its_identity_back() {
        let now = 5_000_000;
        let (root_home, home) = (temp("kept-root"), temp("kept"));
        let (root, cfg) = (config_at(&root_home), config_at(&home));
        create(&root, Some("rooty"), now).unwrap();
        let join_again = || {
            let token = invite(&root, Some("1h"), false, now).unwrap().stdout;
            join(&cfg, &token, Some("leaf"), now).unwrap();
            device_in(&home.join("mesh"))
        };
        let kept = || -> Vec<std::path::PathBuf> {
            std::fs::read_dir(&home)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.is_dir())
                .collect()
        };

        let first = join_again();
        let said = leave(&cfg, true, false, false).unwrap().stdout;
        assert_eq!(device_in(&home.join("mesh")), "absent");
        let [backup] = &kept()[..] else { panic!("{:?}", kept()) };
        assert!(said.contains(backup.to_str().unwrap()), "{said}");
        assert_eq!(device_in(backup), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(backup).unwrap().permissions().mode() & 0o777, 0o700);
        }

        // Joining does not touch it, and the next leave replaces it.
        let second = join_again();
        assert_ne!(second, first);
        assert_eq!(device_in(backup), first);
        leave(&cfg, true, false, false).unwrap();
        let [backup] = &kept()[..] else { panic!("{:?}", kept()) };
        assert_eq!(device_in(backup), second);

        // A stray directory is no identity: the one that is kept stays.
        std::fs::create_dir(home.join("mesh")).unwrap();
        leave(&cfg, true, false, true).unwrap();
        assert_eq!(&kept(), std::slice::from_ref(backup));

        std::fs::rename(backup, home.join("mesh")).unwrap();
        assert_eq!(device_in(&home.join("mesh")), second);
        std::fs::remove_dir_all(home).unwrap();
        std::fs::remove_dir_all(root_home).unwrap();
    }

    #[test]
    fn forgetting_the_root_keeps_no_copy_of_it() {
        let home = temp("forget-root");
        let cfg = config_at(&home);
        create(&cfg, Some("rooty"), 5_000_000).unwrap();
        leave(&cfg, true, true, false).unwrap();
        let left: Vec<_> = std::fs::read_dir(&home)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect();
        assert!(left.is_empty(), "{left:?}");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn leave_force_recovers_corrupt_identity() {
        let now = 4_000_000;
        let home = temp("corrupt");
        let cfg = config_at(&home);
        create(&cfg, Some("rooty"), now).unwrap();
        std::fs::remove_file(home.join("mesh").join("mesh-membership.bin")).unwrap();
        assert!(matches!(
            load_mesh(&home.join("mesh")),
            MeshIdentity::Corrupt(_)
        ));
        let json = status(&cfg, true).unwrap().stdout;
        assert!(json.contains("corrupt"));
        assert!(leave(&cfg, true, false, false).is_err());
        leave(&cfg, true, true, true).unwrap();
        assert!(matches!(
            load_mesh(&home.join("mesh")),
            MeshIdentity::Absent
        ));
    }

    #[test]
    fn interactive_passphrase_stops_after_one_line_without_waiting_for_eof() {
        struct OpenTerminal;
        impl std::io::Read for OpenTerminal {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("attempted to read past Enter"))
            }
        }
        let input = std::io::BufReader::new(b"secret\r\n".as_slice().chain(OpenTerminal));
        assert_eq!(read_stdin_passphrase(input, true).unwrap(), "secret");
    }

    #[test]
    fn passphrase_files_preserve_trailing_spaces_and_tabs() {
        let home = temp("passphrase-whitespace");
        let file = home.join("secret");
        std::fs::write(&file, b" secret \t\r\n").unwrap();
        assert_eq!(read_passphrase(Some(&file)).unwrap(), " secret \t");
    }

    #[test]
    fn passphrase_and_export_guards() {
        let now = 5_000_000;
        let home = temp("export");
        let cfg = config_at(&home);
        create(&cfg, Some("rooty"), now).unwrap();
        assert_eq!(
            export_root(&cfg, "-", "short", false, now).unwrap_err(),
            "passphrase must be at least 12 characters"
        );
        let cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(home.join("mesh")).unwrap();
        let refused = export_root(&cfg, "backup.bin", "twelve chars!!", false, now);
        std::env::set_current_dir(&cwd).unwrap();
        assert!(refused.unwrap_err().contains("identity directory"));
        #[cfg(unix)]
        {
            let key = home.join("mesh").join("mesh-root.pk8");
            let link = temp("link").join("root.link");
            std::os::unix::fs::symlink(&key, &link).unwrap();
            let before = std::fs::read(&key).unwrap();
            assert!(export_root(&cfg, link.to_str().unwrap(), "twelve chars!!", false, now).is_err());
            assert_eq!(std::fs::read(&key).unwrap(), before);
        }
        let secret = format!("{:?}", invite(&cfg, None, false, now).unwrap());
        assert!(!secret.contains("pi-mesh-invite-v1."));
        let report = status(&cfg, true).unwrap().stdout;
        assert!(!report.contains("presentation"));
    }

    #[test]
    fn revoke_unseen_fingerprint_and_invite_and_refuses_self() {
        let now = 6_000_000;
        let home = temp("rev");
        let cfg = config_at(&home);
        create(&cfg, Some("rooty"), now).unwrap();
        let self_fp =
            serde_json::from_str::<serde_json::Value>(&status(&cfg, true).unwrap().stdout).unwrap()
                ["device"]
                .as_str()
                .unwrap()
                .to_string();
        assert!(revoke(&cfg, Some(&self_fp), None)
            .unwrap_err()
            .contains("this machine"));
        assert!(revoke(&cfg, Some(&self_fp.to_ascii_uppercase()), None)
            .unwrap_err()
            .contains("this machine"));
        let unseen = "ab".repeat(32);
        revoke(&cfg, Some(&unseen), None).unwrap();
        let registry =
            std::fs::read_to_string(home.join("mesh").join("mesh-registry.json")).unwrap();
        assert!(registry.contains(&unseen));

        let before = invite(&cfg, Some("1h"), false, now).unwrap();
        let before_id = before
            .stderr
            .strip_prefix("invite-id ")
            .unwrap()
            .to_string();
        revoke(&cfg, None, Some(&before_id)).unwrap();
        let early = config_at(&temp("early"));
        join(&early, &before.stdout, Some("early"), now).unwrap();
        let MeshIdentity::Ready(early_id) = load_mesh(&early.state_dir.join("mesh")) else {
            panic!("early joiner");
        };
        let mut root = RootAuthority::load(&home.join("mesh")).unwrap();
        assert_eq!(
            root.admit_first(
                early_id.presentation.as_bytes(),
                early_id.device.spki(),
                now,
                86_400_000
            )
            .unwrap_err(),
            super::super::identity::IdentityError::Revoked
        );

        let after = invite(&cfg, Some("1h"), false, now).unwrap();
        let after_id = after.stderr.strip_prefix("invite-id ").unwrap().to_string();
        let later = config_at(&temp("later"));
        join(&later, &after.stdout, Some("later"), now).unwrap();
        revoke(&cfg, None, Some(&after_id)).unwrap();
        let MeshIdentity::Ready(later_id) = load_mesh(&later.state_dir.join("mesh")) else {
            panic!("later joiner");
        };
        let mut root = RootAuthority::load(&home.join("mesh")).unwrap();
        assert_eq!(
            root.admit_first(
                later_id.presentation.as_bytes(),
                later_id.device.spki(),
                now,
                86_400_000
            )
            .unwrap_err(),
            super::super::identity::IdentityError::Revoked
        );

        let token = invite(&cfg, Some("1h"), false, now).unwrap();
        let joiner = config_at(&temp("joiner"));
        join(&joiner, &token.stdout, Some("leaf"), now).unwrap();
        let MeshIdentity::Ready(member) = load_mesh(&joiner.state_dir.join("mesh")) else {
            panic!("joiner");
        };
        let fp = fingerprint(member.device.spki());
        revoke(&cfg, Some(&fp.to_ascii_uppercase()), None).unwrap();
        let mut root = RootAuthority::load(&home.join("mesh")).unwrap();
        assert_eq!(
            root.admit_first(
                member.presentation.as_bytes(),
                member.device.spki(),
                now,
                86_400_000
            )
            .unwrap_err(),
            super::super::identity::IdentityError::Revoked
        );
    }

    #[test]
    fn racing_create_losers_report_already_in_a_mesh() {
        let home = temp("race");
        let cfg = config_at(&home);
        let a = cfg.clone();
        let b = cfg.clone();
        let left = std::thread::spawn(move || create(&a, Some("one"), 1_000_000));
        let right = std::thread::spawn(move || create(&b, Some("two"), 1_000_000));
        let results = [left.join().unwrap(), right.join().unwrap()];
        let wins = results.iter().filter(|r| r.is_ok()).count();
        let losses: Vec<_> = results
            .iter()
            .filter_map(|r| r.as_ref().err())
            .cloned()
            .collect();
        assert_eq!(wins, 1, "{results:?}");
        assert!(
            losses.iter().all(|e| e == "already in a mesh"),
            "{losses:?}"
        );
    }

    #[test]
    fn leftover_leaving_dirs_are_swept_and_failed_reexport_keeps_backup() {
        let now = 7_000_000;
        let home = temp("sweep");
        let cfg = config_at(&home);
        create(&cfg, Some("rooty"), now).unwrap();
        let orphan = home.join(".mesh-leaving-dead");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("mesh-root.pk8"), b"stolen").unwrap();
        load_mesh(&home.join("mesh"));
        assert!(!orphan.exists());
        let bak = temp("reexport");
        let dest = bak.join("root.backup");
        export_root(&cfg, dest.to_str().unwrap(), "twelve chars!!", false, now).unwrap();
        let first = std::fs::read(&dest).unwrap();
        let mode = std::fs::metadata(&bak).unwrap().permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if unsafe { libc::geteuid() } == 0 {
                eprintln!("skip: re-export failure via 0o555 does not apply as root");
            } else {
                std::fs::set_permissions(&bak, std::fs::Permissions::from_mode(0o555)).unwrap();
                let failed = export_root(&cfg, dest.to_str().unwrap(), "twelve chars!!", false, now);
                std::fs::set_permissions(&bak, mode).unwrap();
                assert!(failed.is_err());
            }
        }
        assert_eq!(std::fs::read(&dest).unwrap(), first);
        assert_eq!(
            guard_import_sources("-", false).unwrap_err(),
            "cannot read backup and passphrase from stdin; use --passphrase-file"
        );
        assert!(guard_import_sources("-", true).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn leave_waits_on_the_registry_lock() {
        use std::os::fd::AsRawFd;
        let home = temp("lock-wait");
        let cfg = config_at(&home);
        create(&cfg, Some("rooty"), 8_000_000).unwrap();
        let lock_path = home.join(".mesh-registry.lock");
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        unsafe {
            assert_eq!(libc::flock(holder.as_raw_fd(), libc::LOCK_EX), 0);
        }
        let waiting = cfg.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = leave(&waiting, true, true, false);
            tx.send(result).unwrap();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(400))
                .is_err(),
            "leave returned while the registry lock was held"
        );
        drop(holder);
        let result = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("leave stayed blocked after the registry lock was released");
        worker.join().unwrap();
        assert_eq!(result.unwrap().stdout, "left mesh");
        assert!(matches!(
            load_mesh(&home.join("mesh")),
            MeshIdentity::Absent
        ));
    }

    #[cfg(unix)]
    fn open_pty() -> Option<(std::fs::File, std::fs::File)> {
        use std::os::fd::FromRawFd;
        unsafe {
            let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            if master < 0 {
                return None;
            }
            if libc::grantpt(master) != 0 || libc::unlockpt(master) != 0 {
                libc::close(master);
                return None;
            }
            let name = libc::ptsname(master);
            if name.is_null() {
                libc::close(master);
                return None;
            }
            let slave = libc::open(name, libc::O_RDWR | libc::O_NOCTTY);
            if slave < 0 {
                libc::close(master);
                return None;
            }
            Some((
                std::fs::File::from_raw_fd(master),
                std::fs::File::from_raw_fd(slave),
            ))
        }
    }

    #[cfg(unix)]
    #[test]
    fn tty_echo_guard_restores_echo_after_a_normal_return() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        let Some((mut master, slave)) = open_pty() else {
            eprintln!("skip: no pty available");
            return;
        };
        let fd = slave.as_raw_fd();
        unsafe {
            let mut settings = std::mem::zeroed::<libc::termios>();
            assert_eq!(libc::tcgetattr(fd, &mut settings), 0);
            settings.c_lflag |= libc::ECHO;
            assert_eq!(libc::tcsetattr(fd, libc::TCSANOW, &settings), 0);
        }
        master.write_all(b"typed-secret\n").unwrap();
        let got = super::read_passphrase_from_tty(&slave).unwrap();
        assert_eq!(got, "typed-secret");
        unsafe {
            let mut after = std::mem::zeroed::<libc::termios>();
            assert_eq!(libc::tcgetattr(fd, &mut after), 0);
            assert_ne!(
                after.c_lflag & libc::ECHO,
                0,
                "echo still off after a normal return"
            );
        }
    }

    #[test]
    fn loaded_mesh_builds_local_identity_from_its_directory() {
        let home = temp("local-id");
        let cfg = config_at(&home);
        create(&cfg, Some("rooty"), 9_000_000).unwrap();
        let MeshIdentity::Ready(loaded) = load_mesh(&home.join("mesh")) else {
            panic!("expected ready mesh");
        };
        let dir = loaded.dir.clone();
        let spki = loaded.device.spki().to_vec();
        let local = crate::intercom::mesh::handshake::LocalIdentity::from_loaded(*loaded);
        assert_eq!(local.identity_dir(), dir.as_path());
        assert_eq!(local.device_spki(), spki);
        assert!(dir.ends_with("mesh"));
    }

    #[test]
    fn duration_parser_accepts_unit_suffixes() {
        assert_eq!(parse_duration_ms("15").unwrap(), 15_000);
        assert_eq!(parse_duration_ms("2m").unwrap(), 120_000);
        assert_eq!(parse_duration_ms("1h").unwrap(), 3_600_000);
        assert!(parse_duration_ms("0s").is_err());
        assert!(parse_duration_ms("x").is_err());
    }

    #[test]
    fn self_contained_invite_and_join_persists_peers_and_relay() {
        let now = 5_000_000;
        let root_dir = temp("sc-root");
        let mut root_cfg = config_at(&root_dir);
        let pin = "a".repeat(64);
        root_cfg.relay = Some(crate::intercom::config::RelaySection::Valid(
            serde_json::from_value(json!({
                "url": "wss://relay.example.com:7443/relay/v1",
                "key": pin,
            }))
            .unwrap(),
        ));
        create(&root_cfg, Some("root-node"), now).unwrap();
        let token = invite_with_options(&root_cfg, Some("1h"), Some("192.168.1.50:7447"), false, false, now)
            .unwrap()
            .stdout;

        let leaf_home = temp("sc-leaf-home");
        let leaf_cfg = config_at(&leaf_home);
        let out = join_with_home(Some(&leaf_home), &leaf_cfg, &token, Some("leaf-node"), now).unwrap();
        assert!(out.stdout.contains("recorded 1 peer address(es) from invite"), "{}", out.stdout);
        assert!(out.stdout.contains("configured relay from invite"), "{}", out.stdout);

        let book = super::super::peers::load_peers(&leaf_cfg.state_dir);
        assert_eq!(book.peers.len(), 1);
        assert_eq!(book.peers[0].name, "root-node");
        assert_eq!(book.peers[0].addresses[0].addr, "192.168.1.50:7447");
        assert_eq!(book.peers[0].addresses[0].source, "invite");

        let saved_cfg: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(leaf_home.join("config.json")).unwrap()).unwrap();
        assert_eq!(saved_cfg["messaging"]["relay"]["url"], "wss://relay.example.com:7443/relay/v1");
        assert_eq!(saved_cfg["messaging"]["relay"]["key"], pin);
    }

    #[test]
    fn joining_by_invite_copies_every_ohttp_relay_setting() {
        for (gateway, streaming) in [
            (None, None),
            (Some("https://gw.example/keys"), None),
            (None, Some("poll")),
            (Some("https://gw.example/keys"), Some("chunked")),
        ] {
            let (root_home, home) = (temp("ohttp-root"), temp("ohttp-leaf"));
            relay_set(
                &root_home,
                "https://relay.example",
                &"ab".repeat(32),
                Some("ohttp"),
                Some("https://hop.example/"),
                gateway,
                streaming,
            )
            .unwrap();
            let configured = |home: &Path| -> serde_json::Value {
                let path = crate::intercom::config::unified_path(home);
                let root: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                root["messaging"]["relay"].clone()
            };
            let inviter = configured(&root_home);
            let mut root_config = config_at(&root_home);
            root_config.relay = serde_json::from_value(json!({"relay": inviter}))
                .map(|parsed: Config| parsed.relay)
                .unwrap();
            create(&root_config, Some("root"), 5_000_000).unwrap();
            let addr = Some("127.0.0.1:7443");
            let invite =
                invite_with_options(&root_config, None, addr, false, false, 5_000_000).unwrap();
            let token = invite.stdout.trim().to_string();
            let leaf_config = config_at(&home);
            join_with_home(Some(&home), &leaf_config, &token, Some("leaf"), 5_000_000).unwrap();
            assert_eq!(configured(&home), inviter);
        }
    }

    #[test]
    fn changing_the_relay_url_keeps_each_transport_valid() {
        for (transport, raw, expected) in [
            (None, "https://new.example", "wss://new.example/relay/v1"),
            (Some("https"), "new.example", "wss://new.example/relay/v1"),
            (
                Some("ohttp"),
                "https://new.example",
                "https://new.example/relay/v2",
            ),
        ] {
            let mut relay = json!({"url": "old", "key": "ab".repeat(32)});
            if let Some(transport) = transport {
                relay["transport"] = json!(transport);
            }
            if transport == Some("ohttp") {
                relay["ohttpRelay"] = json!("https://hop.example/");
            }
            let mut messaging = serde_json::Map::from_iter([("relay".to_string(), relay)]);
            set_relay_url(&mut messaging, raw).unwrap();
            assert_eq!(messaging["relay"]["url"], expected);
            let parsed: Config = serde_json::from_value(messaging.into()).unwrap();
            assert!(matches!(
                parsed.relay,
                Some(crate::intercom::config::RelaySection::Valid(_))
            ));
        }
    }

    #[test]
    fn demote_root_requires_yes_and_demotes_local_root() {
        let now = 7_000_000;
        let home = temp("cmd-demote");
        let cfg = config_at(&home);
        create(&cfg, Some("rooty"), now).unwrap();

        let refused = demote_root(&cfg, false, now + 10).unwrap_err();
        assert!(refused.contains("--yes"));
        assert!(status(&cfg, false).unwrap().stdout.contains("root yes"));

        let out = demote_root(&cfg, true, now + 20).unwrap();
        assert!(out.stdout.contains("demoted root for mesh"));
        assert!(status(&cfg, false).unwrap().stdout.contains("root no"));

        let second = demote_root(&cfg, true, now + 30).unwrap_err();
        assert_eq!(second, "this machine is not the mesh root");
    }

    #[test]
    fn export_root_demote_writes_backup_and_demotes_but_refuses_stdout() {
        let now = 8_000_000;
        let home = temp("cmd-export-demote");
        let cfg = config_at(&home);
        create(&cfg, Some("rooty"), now).unwrap();

        let err = export_root(&cfg, "-", "twelve chars!!", true, now + 10).unwrap_err();
        assert!(err.contains("stdout"));
        assert!(status(&cfg, false).unwrap().stdout.contains("root yes"));

        let backup_dir = temp("cmd-export-demote-bak");
        let backup = backup_dir.join("root.backup");
        let out = export_root(
            &cfg,
            backup.to_str().unwrap(),
            "twelve chars!!",
            true,
            now + 20,
        )
        .unwrap();
        assert!(out.stdout.contains("demoted local root"));
        assert!(backup.exists());
        assert!(status(&cfg, false).unwrap().stdout.contains("root no"));
    }
}
