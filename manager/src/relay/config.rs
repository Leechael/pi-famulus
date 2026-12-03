//! Fail-closed startup of the standalone relay.
use super::{
    policy::{EnrolledTenants, InNetwork, MemberAuthenticator, RelayPolicy},
    serve::{Limits, Options, RelayServer},
};
use crate::intercom::mesh::identity;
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

/// A persistent Ed25519 TLS key, distinct from all enrolled mesh roots.
/// No key bytes can be obtained from this interface.
pub struct RelayIdentity {
    key: Arc<CertifiedKey>,
    pin: String,
}

impl RelayIdentity {
    pub fn load(path: &Path) -> io::Result<Self> {
        let invalid = || io::Error::other("invalid relay TLS identity");
        let key = read_file(path, MAX_KEY, true).map_err(|_| invalid())?;
        let provider = rustls::crypto::ring::default_provider();
        let signing_key = provider
            .key_provider
            .load_private_key(PrivatePkcs8KeyDer::from(key).into())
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
        let key = Arc::new(CertifiedKey::new(vec![spki.into()], signing_key));
        Ok(Self { key, pin })
    }

    pub fn pin(&self) -> &str {
        &self.pin
    }

    pub(super) fn certified_key(&self) -> Arc<CertifiedKey> {
        self.key.clone()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    bind: SocketAddr,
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
            let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty())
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

    let invalid = || io::Error::new(io::ErrorKind::PermissionDenied, "expected a private relay database and parent directory");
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
    match OpenOptions::new().write(true).create_new(true).mode(0o600).open(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(invalid()),
    }
    validate(false)
}

pub async fn serve_from_config(path: &Path) -> Result<(), String> {
    serve(path).await.map_err(|e| e.to_string())
}

async fn serve(path: &Path) -> io::Result<()> {
    let invalid = || io::Error::other("missing or invalid relay config");
    let path = path.canonicalize().map_err(|_| invalid())?;
    let base = path.parent().ok_or_else(invalid)?;
    let bytes = read_file(&path, MAX_CONFIG, false).map_err(|_| invalid())?;
    let config: Config = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    config.limits.validate()?;
    if config.roots.is_empty()
        || config.roots.len() > MAX_ROOTS
        || config.sqlite.as_os_str().is_empty()
    {
        return Err(invalid());
    }

    let mut tenants = EnrolledTenants::default();
    let mut roots = Vec::with_capacity(config.roots.len());
    for entry in config.roots {
        let invalid_root = || io::Error::other("invalid relay root enrollment");
        let key =
            read_file(&base.join(entry.root_spki), MAX_KEY, false).map_err(|_| invalid_root())?;
        tenants
            .enroll(&key, entry.tenant)
            .map_err(|_| invalid_root())?;
        roots.push(key);
    }

    let key = RelayIdentity::load(&base.join(config.tls_key))?;
    let policy = RelayPolicy::new(MemberAuthenticator, InNetwork, tenants);
    let options = Options { limits: config.limits, plaintext_endpoints: config.plaintext_endpoints };
    let server = RelayServer::prepare(&key, roots, policy, &base.join(config.sqlite), options).await?;
    let stop = stop_signal()?;
    let listener = TcpListener::bind(config.bind).await?;
    // Machine-readable readiness contains only the socket and public SPKI pin.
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
