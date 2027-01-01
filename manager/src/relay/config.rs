//! Fail-closed startup of the standalone relay.
use super::{
    policy::{EnrolledTenants, InNetwork, MemberAuthenticator, RelayPolicy},
    serve::{Limits, Options, RelayServer},
};
use crate::intercom::mesh::identity;
use ring::signature::Ed25519KeyPair;
use rustls::{pki_types::PrivatePkcs8KeyDer, sign::CertifiedKey, SignatureAlgorithm};
use serde::Deserialize;
use std::fs::File;
use std::future::Future;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::TcpListener;

const MAX_CONFIG: u64 = 64 * 1024;
const MAX_ROOTS: usize = 128;
const MAX_KEY: u64 = 1024;
pub const DEFAULT_RELAY_BIND: &str = "0.0.0.0:7443";

/// A persistent Ed25519 TLS key, distinct from all enrolled mesh roots.
/// No key bytes can be obtained from this interface.
#[derive(Clone)]
pub struct RelayIdentity {
    key: Arc<CertifiedKey>,
    pin: String,
    spki: Vec<u8>,
    signing: Arc<Ed25519KeyPair>,
}

impl RelayIdentity {
    pub fn load(path: &Path) -> io::Result<Self> {
        let invalid = || io::Error::other("invalid relay TLS identity");
        let pkcs8 = read_file(path, MAX_KEY, true).map_err(|_| invalid())?;
        Self::from_pkcs8(pkcs8)
    }

    pub(super) fn from_pkcs8(pkcs8: Vec<u8>) -> io::Result<Self> {
        let invalid = || io::Error::other("invalid relay TLS identity");
        let signing = Ed25519KeyPair::from_pkcs8(&pkcs8).map_err(|_| invalid())?;
        let provider = crate::intercom::mesh::pqc_kx::pqc_ring_provider();
        let signing_key = provider
            .key_provider
            .load_private_key(PrivatePkcs8KeyDer::from(pkcs8).into())
            .map_err(|_| invalid())?;
        let spki = signing_key
            .public_key()
            .ok_or_else(invalid)?
            .as_ref()
            .to_vec();
        if signing_key.algorithm() != SignatureAlgorithm::ED25519
            || identity::raw_from_spki(&spki).is_none()
        {
            return Err(invalid());
        }
        let pin = identity::fingerprint(&spki);
        let key = Arc::new(CertifiedKey::new(vec![spki.clone().into()], signing_key));
        Ok(Self {
            key,
            pin,
            spki,
            signing: Arc::new(signing),
        })
    }

    pub fn pin(&self) -> &str {
        &self.pin
    }

    pub fn spki(&self) -> &[u8] {
        &self.spki
    }

    /// Domain-separated Ed25519 signature over `domain || 0x00 || transcript`.
    pub fn sign_domain(&self, domain: &[u8], transcript: &[u8]) -> io::Result<[u8; 64]> {
        let mut message = Vec::with_capacity(domain.len() + 1 + transcript.len());
        message.extend_from_slice(domain);
        message.push(0);
        message.extend_from_slice(transcript);
        self.signing
            .sign(&message)
            .as_ref()
            .try_into()
            .map_err(|_| io::Error::other("invalid relay TLS identity"))
    }

    pub(super) fn certified_key(&self) -> Arc<CertifiedKey> {
        self.key.clone()
    }

    pub fn generate_or_load(path: &Path) -> io::Result<Self> {
        if path.exists() {
            return Self::load(path);
        }
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
            .map_err(|_| io::Error::other("failed to generate Ed25519 relay TLS key"))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let tmp = parent.join(format!(".relay-key-{}.tmp", uuid::Uuid::new_v4()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true).mode(0o600);
            let mut f = opts.open(&tmp)?;
            f.write_all(pkcs8.as_ref())?;
            f.sync_all()?;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, pkcs8.as_ref())?;
        }
        if let Err(err) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        Self::load(path)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    bind: SocketAddr,
    #[serde(default)]
    http_bind: Option<SocketAddr>,
    #[serde(default)]
    transport: Option<String>,
    #[serde(default)]
    allow_non_loopback_http: bool,
    #[serde(default)]
    ohttp_gateway: bool,
    sqlite: PathBuf,
    tls_key: PathBuf,
    roots: Vec<Enrollment>,
    limits: Limits,
    #[serde(default)]
    plaintext_endpoints: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enrollment {
    root_spki: PathBuf,
    tenant: String,
}

#[cfg(unix)]
fn private_file_metadata(metadata: &std::fs::Metadata, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    metadata.uid() == uid && metadata.mode() & 0o077 == 0
}

fn read_file(path: &Path, max: u64, private: bool) -> io::Result<Vec<u8>> {
    let invalid = || io::Error::other("invalid relay file");
    if !path.metadata()?.is_file() {
        return Err(invalid());
    }
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > max {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        // SAFETY: geteuid takes no arguments and cannot invalidate memory.
        let uid = unsafe { libc::geteuid() };
        if private && !private_file_metadata(&metadata, uid) {
            return Err(invalid());
        }
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(invalid());
    }
    Ok(bytes)
}

pub(super) fn canonical_sqlite(path: &Path) -> io::Result<PathBuf> {
    let invalid = || io::Error::other("invalid relay database path");
    let filename = path.file_name().ok_or_else(invalid)?;
    if filename == ":memory:" {
        return Err(invalid());
    }
    match path.symlink_metadata() {
        Ok(_) => {
            let canonical = path.canonicalize().map_err(|_| invalid())?;
            if !canonical.is_file() {
                return Err(invalid());
            }
            Ok(canonical)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let parent = parent.canonicalize().map_err(|_| invalid())?;
            if !parent.is_dir() {
                return Err(invalid());
            }
            Ok(parent.join(filename))
        }
        Err(_) => Err(invalid()),
    }
}

// Prepare the database before SQLite can create a file with its default mode.
#[cfg(unix)]
pub(super) fn secure_sqlite(path: &Path) -> io::Result<()> {
    use std::fs::{self, OpenOptions};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let invalid = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "expected a private relay database and parent directory",
        )
    };
    // SAFETY: geteuid takes no arguments and cannot invalidate memory.
    let uid = unsafe { libc::geteuid() };
    let private = |metadata: &fs::Metadata| private_file_metadata(metadata, uid);
    let parent = path.parent().ok_or_else(invalid)?;
    let metadata = parent.metadata().map_err(|_| invalid())?;
    if !metadata.is_dir() || !private(&metadata) {
        return Err(invalid());
    }

    let validate = |database_may_be_missing: bool| {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut name = path.as_os_str().to_os_string();
            name.push(suffix);
            match fs::symlink_metadata(name) {
                Ok(metadata)
                    if metadata.is_file() && metadata.nlink() == 1 && private(&metadata) => {}
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound
                        && (database_may_be_missing || !suffix.is_empty()) => {}
                _ => return Err(invalid()),
            }
        }
        Ok(())
    };

    validate(true)?;
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(invalid()),
    }
    validate(false)
}

pub struct RelayServeOptions {
    pub config: Option<PathBuf>,
    pub dir: Option<PathBuf>,
    pub bind: Option<String>,
    pub roots: Vec<String>,
    pub plaintext_endpoints: bool,
    pub transport: Option<String>,
    pub http_bind: Option<String>,
    pub allow_non_loopback_http: bool,
    pub ohttp_gateway: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRoot {
    pubkey: String,
    #[serde(default)]
    tenant: String,
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRootsFile {
    #[serde(default)]
    bind: Option<String>,
    #[serde(default)]
    plaintext_endpoints: Option<bool>,
    #[serde(default)]
    roots: Vec<StoredRoot>,
}

fn ensure_private_relay_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        if !dir.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let meta = dir.metadata()?;
        let uid = unsafe { libc::geteuid() };
        if !meta.is_dir() || !private_file_metadata(&meta, uid) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "expected a private relay database and parent directory; run 'chmod 0700 {}'",
                    dir.display()
                ),
            ));
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn resolve_root_bytes(spec: &str, base: &Path, home: &Path) -> Result<Vec<u8>, String> {
    let trimmed = spec.trim();
    if trimmed.eq_ignore_ascii_case("local") {
        let mesh_dir = home.join("messaging").join("mesh");
        return match identity::load_mesh(&mesh_dir) {
            identity::MeshIdentity::Ready(loaded) => Ok(loaded.root_spki),
            identity::MeshIdentity::Absent => Err(format!(
                "no local mesh identity found in {}; run 'pi-famulus mesh init' first",
                mesh_dir.display()
            )),
            identity::MeshIdentity::Corrupt(r) => {
                Err(format!("local mesh identity is corrupt: {r}"))
            }
        };
    }
    if trimmed.starts_with(identity::ROOT_PUBKEY_PREFIX)
        || (trimmed.len() == 88 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return identity::parse_root_pubkey(trimmed);
    }
    let path = base.join(trimmed);
    let bytes = read_file(&path, MAX_KEY, false).map_err(|e| {
        format!(
            "cannot read root_spki {}: {e} (expected a DER SPKI file, 'pi-mesh-root-pub-v1.<base64>', or 'local')",
            path.display()
        )
    })?;
    if identity::raw_from_spki(&bytes).is_none() {
        return Err(format!(
            "{} is not a valid Ed25519 SPKI DER public key (hint: do not pass a private .pk8 key; export public key with 'pi-famulus mesh pubkey')",
            path.display()
        ));
    }
    Ok(bytes)
}

fn load_stored_roots(dir: &Path) -> Result<StoredRootsFile, String> {
    let path = dir.join("roots.json");
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            serde_json::from_str(&text).map_err(|e| format!("invalid {}: {e}", path.display()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(StoredRootsFile::default()),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

fn save_stored_roots(dir: &Path, data: &StoredRootsFile) -> Result<(), String> {
    let path = dir.join("roots.json");
    let bytes = serde_json::to_vec_pretty(data).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!(".roots-{}.tmp", uuid::Uuid::new_v4()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        f.write_all(&bytes).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    std::fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("write {}: {e}", path.display())
    })
}

fn connect_hint(addr: SocketAddr, pin: &str) -> String {
    let host = if addr.ip().is_unspecified() {
        crate::intercom::mesh::net::detect_local_ips()
            .into_iter()
            .next()
            .map(|ip| match ip {
                std::net::IpAddr::V4(v4) => format!("{v4}:{}", addr.port()),
                std::net::IpAddr::V6(v6) => format!("[{v6}]:{}", addr.port()),
            })
            .unwrap_or_else(|| format!("<your-host>:{}", addr.port()))
    } else {
        addr.to_string()
    };
    format!("pi-famulus mesh relay set wss://{host} --pin {pin}")
}

pub fn init_relay(
    home: &Path,
    dir: Option<&Path>,
    bind: Option<&str>,
    root_specs: &[String],
) -> Result<String, String> {
    let dir = dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join("relay"));
    ensure_private_relay_dir(&dir).map_err(|e| e.to_string())?;
    let key = RelayIdentity::generate_or_load(&dir.join("relay.pkcs8"))
        .map_err(|e| format!("relay TLS key {}: {e}", dir.join("relay.pkcs8").display()))?;
    let mut stored = load_stored_roots(&dir)?;
    if let Some(b) = bind {
        let _: SocketAddr = b
            .parse()
            .map_err(|e| format!("invalid --bind address {b:?}: {e}"))?;
        stored.bind = Some(b.to_string());
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| dir.clone());
    for spec in root_specs {
        let bytes = resolve_root_bytes(spec, &cwd, home)?;
        let fp = identity::fingerprint(&bytes);
        let encoded = identity::encode_root_pubkey(&bytes);
        if !stored.roots.iter().any(|r| {
            identity::parse_root_pubkey(&r.pubkey).ok().as_deref() == Some(bytes.as_slice())
        }) {
            stored.roots.push(StoredRoot {
                pubkey: encoded,
                tenant: fp,
            });
        }
    }
    if stored.roots.is_empty() {
        if let Ok(bytes) = resolve_root_bytes("local", &cwd, home) {
            let fp = identity::fingerprint(&bytes);
            stored.roots.push(StoredRoot {
                pubkey: identity::encode_root_pubkey(&bytes),
                tenant: fp,
            });
        }
    }
    save_stored_roots(&dir, &stored)?;
    let bind_str = stored.bind.as_deref().unwrap_or(DEFAULT_RELAY_BIND);
    let hint = bind_str
        .parse::<SocketAddr>()
        .map(|addr| connect_hint(addr, key.pin()))
        .unwrap_or_else(|_| {
            format!(
                "pi-famulus mesh relay set wss://{bind_str} --pin {}",
                key.pin()
            )
        });
    Ok(format!(
        "initialized relay in {}\nspki_pin: {}\nroots:    {}\nbind:     {}\nclient:   {hint}",
        dir.display(),
        key.pin(),
        stored.roots.len(),
        bind_str
    ))
}

pub fn info_relay(home: &Path, dir: Option<&Path>, as_json: bool) -> Result<String, String> {
    let dir = dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join("relay"));
    let key_path = dir.join("relay.pkcs8");
    if !key_path.exists() {
        return Err(format!(
            "relay not initialized in {} (run 'pi-famulus relay init' or 'pi-famulus relay serve')",
            dir.display()
        ));
    }
    let key = RelayIdentity::load(&key_path)
        .map_err(|e| format!("cannot load {}: {e}", key_path.display()))?;
    let stored = load_stored_roots(&dir)?;
    let bind_str = stored.bind.as_deref().unwrap_or(DEFAULT_RELAY_BIND);
    let hint = bind_str
        .parse::<SocketAddr>()
        .map(|addr| connect_hint(addr, key.pin()))
        .unwrap_or_else(|_| {
            format!(
                "pi-famulus mesh relay set wss://{bind_str} --pin {}",
                key.pin()
            )
        });
    if as_json {
        let ohttp_keys_present = dir.join("ohttp-keys.bin").exists();
        return Ok(serde_json::json!({
            "dir": dir,
            "bind": bind_str,
            "spki_pin": key.pin(),
            "plaintext_endpoints": stored.plaintext_endpoints.unwrap_or(false),
            "ohttp_keys_present": ohttp_keys_present,
            "roots": stored.roots.iter().map(|r| {
                let fp = identity::parse_root_pubkey(&r.pubkey)
                    .map(|b| identity::fingerprint(&b))
                    .unwrap_or_default();
                serde_json::json!({"fingerprint": fp, "tenant": r.tenant})
            }).collect::<Vec<_>>(),
            "connect_command": hint,
        })
        .to_string());
    }
    let mut lines = vec![
        format!("dir:      {}", dir.display()),
        format!("bind:     {bind_str}"),
        format!("spki_pin: {}", key.pin()),
        format!("roots:    {}", stored.roots.len()),
        format!("client:   {hint}"),
    ];
    for r in &stored.roots {
        let fp = identity::parse_root_pubkey(&r.pubkey)
            .map(|b| identity::fingerprint(&b))
            .unwrap_or_else(|_| "<invalid>".into());
        lines.push(format!(
            "  - {fp} (tenant: {})",
            if r.tenant.is_empty() { &fp } else { &r.tenant }
        ));
    }
    Ok(lines.join("\n"))
}

pub fn manage_roots(
    home: &Path,
    dir: Option<&Path>,
    op: &str,
    spec: Option<&str>,
    tenant: Option<&str>,
) -> Result<String, String> {
    let dir = dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join("relay"));
    ensure_private_relay_dir(&dir).map_err(|e| e.to_string())?;
    let mut stored = load_stored_roots(&dir)?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| dir.clone());
    match op {
        "ls" => {
            if stored.roots.is_empty() {
                return Ok("no roots enrolled".into());
            }
            let lines: Vec<String> = stored
                .roots
                .iter()
                .map(|r| {
                    let fp = identity::parse_root_pubkey(&r.pubkey)
                        .map(|b| identity::fingerprint(&b))
                        .unwrap_or_else(|_| "<invalid>".into());
                    format!(
                        "{fp}\t{}",
                        if r.tenant.is_empty() { &fp } else { &r.tenant }
                    )
                })
                .collect();
            Ok(lines.join("\n"))
        }
        "add" => {
            let spec = spec.ok_or("root pubkey, file path, or 'local' is required")?;
            let bytes = resolve_root_bytes(spec, &cwd, home)?;
            let fp = identity::fingerprint(&bytes);
            let tenant_name = tenant.filter(|t| !t.is_empty()).unwrap_or(&fp).to_string();
            if stored.roots.iter().any(|r| {
                identity::parse_root_pubkey(&r.pubkey).ok().as_deref() == Some(bytes.as_slice())
            }) {
                return Err(format!("root {fp} is already enrolled"));
            }
            stored.roots.push(StoredRoot {
                pubkey: identity::encode_root_pubkey(&bytes),
                tenant: tenant_name.clone(),
            });
            save_stored_roots(&dir, &stored)?;
            Ok(format!("enrolled root {fp} (tenant {tenant_name})"))
        }
        "rm" => {
            let target = spec.ok_or("root fingerprint or tenant name is required")?;
            let before = stored.roots.len();
            stored.roots.retain(|r| {
                let fp = identity::parse_root_pubkey(&r.pubkey)
                    .map(|b| identity::fingerprint(&b))
                    .unwrap_or_default();
                !fp.starts_with(&target.to_ascii_lowercase()) && r.tenant != target
            });
            if stored.roots.len() == before {
                return Err(format!("no enrolled root matching {target:?}"));
            }
            save_stored_roots(&dir, &stored)?;
            Ok(format!("removed {} root(s)", before - stored.roots.len()))
        }
        other => Err(format!("unknown root operation {other:?}")),
    }
}

pub async fn serve_with_options(home: &Path, opts: RelayServeOptions) -> Result<(), String> {
    if let Some(config_path) = opts.config {
        return serve(&config_path).await.map_err(|e| e.to_string());
    }
    serve_zero_config(home, opts).await
}

async fn serve_zero_config(home: &Path, opts: RelayServeOptions) -> Result<(), String> {
    let dir = opts.dir.unwrap_or_else(|| home.join("relay"));
    ensure_private_relay_dir(&dir).map_err(|e| e.to_string())?;
    let key_path = dir.join("relay.pkcs8");
    let key = RelayIdentity::generate_or_load(&key_path).map_err(|e| {
        format!(
            "relay TLS key {}: {e} (ensure file is owner-only mode 0600)",
            key_path.display()
        )
    })?;
    let mut stored = load_stored_roots(&dir)?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| dir.clone());
    let mut root_entries: Vec<(Vec<u8>, String)> = Vec::new();
    for entry in &stored.roots {
        let bytes = identity::parse_root_pubkey(&entry.pubkey).map_err(|e| {
            format!(
                "invalid enrolled root in {}: {e}",
                dir.join("roots.json").display()
            )
        })?;
        let tenant = if entry.tenant.is_empty() {
            identity::fingerprint(&bytes)
        } else {
            entry.tenant.clone()
        };
        root_entries.push((bytes, tenant));
    }
    for spec in &opts.roots {
        let bytes = resolve_root_bytes(spec, &cwd, home)?;
        let fp = identity::fingerprint(&bytes);
        if !root_entries.iter().any(|(b, _)| b == &bytes) {
            root_entries.push((bytes.clone(), fp.clone()));
            stored.roots.push(StoredRoot {
                pubkey: identity::encode_root_pubkey(&bytes),
                tenant: fp,
            });
            save_stored_roots(&dir, &stored)?;
        }
    }
    if root_entries.is_empty() {
        if let Ok(bytes) = resolve_root_bytes("local", &cwd, home) {
            let fp = identity::fingerprint(&bytes);
            root_entries.push((bytes.clone(), fp.clone()));
            stored.roots.push(StoredRoot {
                pubkey: identity::encode_root_pubkey(&bytes),
                tenant: fp,
            });
            save_stored_roots(&dir, &stored)?;
        }
    }
    if root_entries.is_empty() {
        return Err(
            "no mesh root enrolled; run 'pi-famulus mesh init' on this machine or pass '--root <pubkey>' (export on your root machine with 'pi-famulus mesh pubkey')"
                .into(),
        );
    }
    let mut tenants = EnrolledTenants::default();
    let mut roots = Vec::with_capacity(root_entries.len());
    for (bytes, tenant) in root_entries {
        tenants
            .enroll(&bytes, tenant)
            .map_err(|_| "duplicate root enrollment".to_string())?;
        roots.push(bytes);
    }
    let bind_str = opts
        .bind
        .as_deref()
        .or(stored.bind.as_deref())
        .unwrap_or(DEFAULT_RELAY_BIND);
    let bind_addr: SocketAddr = bind_str
        .parse()
        .map_err(|e| format!("invalid relay bind address {bind_str:?}: {e}"))?;
    let policy = RelayPolicy::new(MemberAuthenticator, InNetwork, tenants);
    let options = Options {
        limits: Limits::default(),
        plaintext_endpoints: opts.plaintext_endpoints
            || stored.plaintext_endpoints.unwrap_or(false),
        #[cfg(test)]
        list_rows: None,
        #[cfg(test)]
        heartbeat: None,
        #[cfg(test)]
        legacy: false,
        #[cfg(test)]
        handshake: None,
        #[cfg(test)]
        http_lease_ttl: None,
        #[cfg(test)]
        http_replay_cap: None,
        #[cfg(test)]
        http_write_time: None,
        #[cfg(test)]
        http_buffer_bytes: None,
    };
    let sqlite_path = dir.join("relay.sqlite3");
    let mut server = RelayServer::prepare(&key, roots, policy, &sqlite_path, options)
        .await
        .map_err(|e| format!("relay preparation failed ({}): {e}", sqlite_path.display()))?;
    let transport = opts.transport.as_deref().unwrap_or("rpk");
    if !matches!(transport, "rpk" | "proxy" | "dual") {
        return Err(format!(
            "invalid --transport {transport:?}; expected rpk, proxy, or dual"
        ));
    }
    if opts.ohttp_gateway {
        if transport == "rpk" {
            return Err(
                "--ohttp-gateway requires --transport proxy or --transport dual".into(),
            );
        }
        let ring = super::ohttp::key_config::KeyRing::load_or_generate(&dir.join("ohttp-keys.bin"))?;
        server = server.with_ohttp_keys(ring);
    }
    let stop = stop_signal().map_err(|e| e.to_string())?;
    let http_bind: SocketAddr = opts
        .http_bind
        .as_deref()
        .unwrap_or("127.0.0.1:7444")
        .parse()
        .map_err(|e| format!("invalid --http-bind: {e}"))?;
    match transport {
        "proxy" => {
            ensure_http_bind(http_bind, opts.allow_non_loopback_http)?;
            let listener = TcpListener::bind(http_bind)
                .await
                .map_err(|e| format!("cannot bind relay http on {http_bind}: {e}"))?;
            let addr = listener.local_addr().map_err(|e| e.to_string())?;
            print_listen(addr, key.pin())?;
            eprintln!(
                "pi-famulus relay proxy listening on {addr} (spki_pin: {})\nPut cloudflared/Caddy in front, then: pi-famulus mesh relay set wss://<public-host> --pin {} --transport https",
                key.pin(),
                key.pin()
            );
            server
                .run_proxy(listener, stop)
                .await
                .map_err(|e| e.to_string())
        }
        "dual" => {
            ensure_http_bind(http_bind, opts.allow_non_loopback_http)?;
            let rpk = TcpListener::bind(bind_addr)
                .await
                .map_err(|e| format!("cannot bind relay on {bind_addr}: {e}"))?;
            let http = TcpListener::bind(http_bind)
                .await
                .map_err(|e| format!("cannot bind relay http on {http_bind}: {e}"))?;
            let addr = rpk.local_addr().map_err(|e| e.to_string())?;
            print_listen(addr, key.pin())?;
            eprintln!(
                "pi-famulus relay dual rpk {addr} http {} (spki_pin: {})",
                http.local_addr().map_err(|e| e.to_string())?,
                key.pin()
            );
            server
                .run_dual(rpk, http, stop)
                .await
                .map_err(|e| e.to_string())
        }
        _ => {
            let listener = TcpListener::bind(bind_addr)
                .await
                .map_err(|e| format!("cannot bind relay on {bind_addr}: {e}"))?;
            let addr = listener.local_addr().map_err(|e| e.to_string())?;
            print_listen(addr, key.pin())?;
            eprintln!(
                "pi-famulus relay listening on {addr} (spki_pin: {})\nConnect client: {}",
                key.pin(),
                connect_hint(addr, key.pin())
            );
            server.run(listener, stop).await.map_err(|e| e.to_string())
        }
    }
}

fn print_listen(addr: SocketAddr, pin: &str) -> Result<(), String> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{{\"listen\":\"{addr}\",\"spki_pin\":\"{pin}\"}}")
        .map_err(|e| e.to_string())?;
    stdout.flush().map_err(|e| e.to_string())
}

fn ensure_http_bind(addr: SocketAddr, allow_non_loopback: bool) -> Result<(), String> {
    if allow_non_loopback || addr.ip().is_loopback() {
        Ok(())
    } else {
        Err("http_bind must be loopback unless --allow-non-loopback-http is set".into())
    }
}

pub async fn serve_from_config(path: &Path) -> Result<(), String> {
    serve(path).await.map_err(|e| e.to_string())
}

async fn serve(path: &Path) -> io::Result<()> {
    let path = path
        .canonicalize()
        .map_err(|e| io::Error::new(e.kind(), format!("relay config {}: {e}", path.display())))?;
    let base = path.parent().ok_or_else(|| {
        io::Error::other(format!(
            "relay config {} has no parent directory",
            path.display()
        ))
    })?;
    let bytes = read_file(&path, MAX_CONFIG, false).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("cannot read relay config {}: {e}", path.display()),
        )
    })?;
    let config: Config = serde_json::from_slice(&bytes)
        .map_err(|e| io::Error::other(format!("parse relay config {}: {e}", path.display())))?;
    config.limits.validate()?;
    if config.roots.is_empty() {
        return Err(io::Error::other(format!(
            "relay config {}: 'roots' must contain at least one root enrollment",
            path.display()
        )));
    }
    if config.roots.len() > MAX_ROOTS {
        return Err(io::Error::other(format!(
            "relay config {}: 'roots' exceeds maximum of {MAX_ROOTS}",
            path.display()
        )));
    }
    if config.sqlite.as_os_str().is_empty() {
        return Err(io::Error::other(format!(
            "relay config {}: 'sqlite' path must not be empty",
            path.display()
        )));
    }

    let mut tenants = EnrolledTenants::default();
    let mut roots = Vec::with_capacity(config.roots.len());
    for (idx, entry) in config.roots.into_iter().enumerate() {
        let key =
            resolve_root_bytes(&entry.root_spki.to_string_lossy(), base, base).map_err(|e| {
                io::Error::other(format!("relay config {} roots[{idx}]: {e}", path.display()))
            })?;
        tenants.enroll(&key, entry.tenant).map_err(|_| {
            io::Error::other(format!(
                "relay config {} roots[{idx}]: invalid or duplicate root/tenant enrollment",
                path.display()
            ))
        })?;
        roots.push(key);
    }

    let key_path = base.join(&config.tls_key);
    let key = RelayIdentity::load(&key_path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "invalid relay TLS identity at {}: {e} (must be owner-only mode 0600 Ed25519 PKCS#8 DER)",
                key_path.display()
            ),
        )
    })?;
    let policy = RelayPolicy::new(MemberAuthenticator, InNetwork, tenants);
    let options = Options {
        limits: config.limits,
        plaintext_endpoints: config.plaintext_endpoints,
        #[cfg(test)]
        list_rows: None,
        #[cfg(test)]
        heartbeat: None,
        #[cfg(test)]
        legacy: false,
        #[cfg(test)]
        handshake: None,
        #[cfg(test)]
        http_lease_ttl: None,
        #[cfg(test)]
        http_replay_cap: None,
        #[cfg(test)]
        http_write_time: None,
        #[cfg(test)]
        http_buffer_bytes: None,
    };
    let mut server =
        RelayServer::prepare(&key, roots, policy, &base.join(config.sqlite), options).await?;
    let transport = config.transport.as_deref().unwrap_or("rpk");
    if config.ohttp_gateway {
        if transport == "rpk" {
            return Err(io::Error::other(
                "ohttp_gateway requires transport 'proxy' or 'dual'",
            ));
        }
        let ring = super::ohttp::key_config::KeyRing::load_or_generate(&base.join("ohttp-keys.bin"))
            .map_err(io::Error::other)?;
        server = server.with_ohttp_keys(ring);
    }
    let stop = stop_signal()?;
    match transport {
        "proxy" => {
            let http_bind = config
                .http_bind
                .unwrap_or_else(|| "127.0.0.1:7444".parse().unwrap());
            ensure_http_bind(http_bind, config.allow_non_loopback_http)
                .map_err(io::Error::other)?;
            let listener = TcpListener::bind(http_bind).await?;
            let addr = listener.local_addr()?;
            {
                let mut stdout = io::stdout().lock();
                writeln!(
                    stdout,
                    "{{\"listen\":\"{addr}\",\"spki_pin\":\"{}\"}}",
                    key.pin()
                )?;
                stdout.flush()?;
            }
            server.run_proxy(listener, stop).await
        }
        "dual" => {
            let http_bind = config
                .http_bind
                .unwrap_or_else(|| "127.0.0.1:7444".parse().unwrap());
            ensure_http_bind(http_bind, config.allow_non_loopback_http)
                .map_err(io::Error::other)?;
            let rpk = TcpListener::bind(config.bind).await?;
            let http = TcpListener::bind(http_bind).await?;
            let addr = rpk.local_addr()?;
            {
                let mut stdout = io::stdout().lock();
                writeln!(
                    stdout,
                    "{{\"listen\":\"{addr}\",\"spki_pin\":\"{}\"}}",
                    key.pin()
                )?;
                stdout.flush()?;
            }
            server.run_dual(rpk, http, stop).await
        }
        "rpk" => {
            let listener = TcpListener::bind(config.bind).await?;
            let addr = listener.local_addr()?;
            {
                let mut stdout = io::stdout().lock();
                writeln!(
                    stdout,
                    "{{\"listen\":\"{addr}\",\"spki_pin\":\"{}\"}}",
                    key.pin()
                )?;
                stdout.flush()?;
            }
            server.run(listener, stop).await
        }
        other => Err(io::Error::other(format!("invalid transport {other:?}"))),
    }
}

#[cfg(unix)]
fn stop_signal() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {},
            _ = interrupt.recv() => {},
        }
    })
}

#[cfg(windows)]
fn stop_signal() -> io::Result<impl Future<Output = ()>> {
    let mut interrupt = tokio::signal::windows::ctrl_c()?;
    Ok(async move {
        interrupt.recv().await;
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::private_file_metadata;
    use std::fs::OpenOptions;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    #[test]
    fn private_file_metadata_requires_effective_owner_and_private_mode() {
        let dir = crate::relay::tests::TempDir::new();
        let path = dir.0.join("private");
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        let metadata = path.metadata().unwrap();
        let uid = metadata.uid();

        assert!(private_file_metadata(&metadata, uid));
        assert!(!private_file_metadata(&metadata, uid ^ 1));

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(!private_file_metadata(&path.metadata().unwrap(), uid));
    }
}
