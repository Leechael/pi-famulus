//! Fail-closed startup of the standalone relay.
use super::{
    policy::{EnrolledTenants, InNetwork, MemberAuthenticator, RelayPolicy},
    serve::{Limits, RelayServer},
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
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enrollment {
    root_spki: PathBuf,
    tenant: String,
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
        use std::os::unix::fs::PermissionsExt;
        if private && metadata.permissions().mode() & 0o077 != 0 {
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

fn canonical_sqlite(path: &Path) -> io::Result<PathBuf> {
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
            let parent = path.parent().ok_or_else(invalid)?;
            let parent = parent.canonicalize().map_err(|_| invalid())?;
            if !parent.is_dir() {
                return Err(invalid());
            }
            Ok(parent.join(filename))
        }
        Err(_) => Err(invalid()),
    }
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
    let db = canonical_sqlite(&base.join(config.sqlite))?;
    let policy = RelayPolicy::new(MemberAuthenticator, InNetwork, tenants);
    let server = RelayServer::prepare(&key, roots, policy, &db, config.limits).await?;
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
