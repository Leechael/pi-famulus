use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::pbkdf2::{self, PBKDF2_HMAC_SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

const MEMBER_DOMAIN: &[u8] = b"pi-famulus/mesh/member/v1";
const DELEGATION_DOMAIN: &[u8] = b"pi-famulus/mesh/delegation/v1";
const FIRST_DOMAIN: &[u8] = b"pi-famulus/mesh/first-credential/v1";
const ROOT_DEVICE_DOMAIN: &[u8] = b"pi-famulus/mesh/root-device/v1";
const MEMBER_PAYLOAD_VERSION: u8 = 1;
const DELEGATION_PAYLOAD_VERSION: u8 = 1;
const FIRST_PAYLOAD_VERSION: u8 = 1;
const ROOT_DEVICE_PAYLOAD_VERSION: u8 = 1;
const MEMBER_BUNDLE_KIND: u8 = 1;
const FIRST_BUNDLE_KIND: u8 = 2;
const INVITE_PREFIX: &str = "pi-mesh-invite-v1.";
const INVITE_MAGIC: &[u8; 4] = b"PMI1";
const ROOT_BACKUP_PREFIX: &str = "pi-mesh-root-v1.";
const ROOT_BACKUP_MAGIC: &[u8; 4] = b"PMB1";
const ROOT_PLAINTEXT_MAGIC: &[u8; 4] = b"PMR1";
const PBKDF2_ITERATIONS: u32 = 600_000;
const BACKUP_SALT_LEN: usize = 16;
const BACKUP_NONCE_LEN: usize = 12;
const ED25519_SPKI_PREFIX: &[u8] = &[
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];
const SIGNATURE_LEN: usize = 64;
pub(crate) const SKEW_MS: u64 = 5 * 60 * 1000;
const ROOT_KEY_FILE: &str = "mesh-root.pk8";
const DEVICE_KEY_FILE: &str = "mesh-device.pk8";
const REGISTRY_FILE: &str = "mesh-registry.json";
const MEMBERSHIP_FILE: &str = "mesh-membership.bin";
const ISSUED_FILE: &str = "mesh-issued.json";
const TRUST_FILE: &str = "mesh-trust.json";
const REGISTRY_LOCK_KIND: &str = "registry";
const TRANSFER_LOCK_KIND: &str = "root-transfer";

/// The longest device name, in bytes. A hostname, which is the default name,
/// is at most 255 bytes long. A handshake hello carries the name twice, as
/// text and inside the credential, and may be 16 KiB long: a name of this
/// length takes under a tenth of that, however JSON escapes it.
pub const MAX_DEVICE_NAME_BYTES: usize = 255;

/// What keeps `name` from being a device name, if anything does. A name is 1
/// to [`MAX_DEVICE_NAME_BYTES`] bytes of text without control characters or
/// line breaks: every machine of the mesh prints it on terminals and in logs.
pub fn device_name_fault(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        Some("device name must not be empty")
    } else if name.len() > MAX_DEVICE_NAME_BYTES {
        Some("device name must be at most 255 bytes long")
    } else if name
        .chars()
        .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
    {
        Some("device name must not contain control characters or line breaks")
    } else {
        None
    }
}

/// Path of an advisory lock file for the identity directory `dir`.
///
/// The lock lives next to the directory, never inside it: `forget_mesh` and
/// the commit path rename the directory while holding the lock, and Windows
/// refuses to rename a directory that contains a file with an open handle.
pub(crate) fn sibling_lock_path(dir: &Path, kind: &str) -> Result<PathBuf, IdentityError> {
    let name = dir.file_name().ok_or(IdentityError::Io)?;
    let mut file = std::ffi::OsString::from(".");
    file.push(name);
    file.push(format!("-{kind}.lock"));
    Ok(dir.parent().unwrap_or_else(|| Path::new("")).join(file))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MeshStamp {
    membership: Option<(u64, u64)>,
    registry: Option<(u64, u64)>,
    root_key: Option<(u64, u64)>,
}

impl MeshStamp {
    /// Installing our credential acknowledges only the membership file.
    /// Leave any registry change pending for the running root to process.
    pub(super) fn with_registry_from(mut self, previous: &Self) -> Self {
        self.registry = previous.registry;
        self
    }
}

pub fn mesh_stamp(state_dir: &Path) -> MeshStamp {
    mesh_dir_stamp(&state_dir.join("mesh"))
}

pub fn mesh_dir_stamp(dir: &Path) -> MeshStamp {
    MeshStamp {
        membership: file_stamp(&dir.join(MEMBERSHIP_FILE)),
        registry: file_stamp(&dir.join(REGISTRY_FILE)),
        root_key: file_stamp(&dir.join(ROOT_KEY_FILE)),
    }
}

/// Own writes must not hide a concurrent change to any other identity file.
pub fn own_registry_write(before: &MeshStamp, after: &MeshStamp) -> bool {
    after.registry.is_some()
        && before.membership == after.membership
        && before.root_key == after.root_key
}

pub fn own_membership_write(before: &MeshStamp, after: &MeshStamp) -> bool {
    after.membership.is_some()
        && before.registry == after.registry
        && before.root_key == after.root_key
}

fn file_stamp(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as u64;
    Some((modified, meta.len()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialKind {
    Member,
    First,
}

#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedMember {
    pub spki: Vec<u8>,
    pub name: String,
    pub not_after: u64,
    pub kind: CredentialKind,
    pub invite_id: Option<[u8; 16]>,
    pub invite_not_after: Option<u64>,
    pub(super) invite_delegate_spki: Option<Vec<u8>>,
}

impl std::fmt::Debug for VerifiedMember {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedMember")
            .field("spki", &"<redacted>")
            .field("name", &"<redacted>")
            .field("not_after", &self.not_after)
            .field("kind", &self.kind)
            .field("invite_id", &self.invite_id.map(|_| "<redacted>"))
            .field("invite_not_after", &self.invite_not_after)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyError {
    WrongMesh,
    BadSignature,
    Expired,
    NotYetValid,
    KeyMismatch,
    Malformed,
    DelegationExpired,
    DelegationMisuse,
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::WrongMesh => "credential belongs to another mesh",
            Self::BadSignature => "credential signature is invalid",
            Self::Expired => "credential has expired",
            Self::NotYetValid => "credential is not yet valid",
            Self::KeyMismatch => "credential key does not match the secure channel",
            Self::Malformed => "credential is malformed",
            Self::DelegationExpired => "delegation has expired",
            Self::DelegationMisuse => "delegation is not authorized for this operation",
        };
        f.write_str(text)
    }
}

impl std::error::Error for VerifyError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityError {
    AlreadyInitialized,
    NotInitialized,
    InvalidValidity,
    Io,
    Crypto,
    Malformed,
    InvalidPassphrase,
    InviteUsed,
    InviteExpired,
    UnknownMember,
    Revoked,
    DelegationMisuse,
    WrongMesh,
    CorruptLocalIdentity,
    NotRoot,
    TransferInProgress,
    /// The device name cannot be used; see [`device_name_fault`].
    InvalidName(&'static str),
}

impl std::fmt::Display for IdentityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::AlreadyInitialized => "mesh identity is already initialized",
            Self::NotInitialized => "mesh identity is not initialized",
            Self::InvalidValidity => "identity validity interval is invalid",
            Self::Io => "mesh identity storage failed",
            Self::Crypto => "mesh identity cryptography failed",
            Self::Malformed => "mesh identity data is malformed",
            Self::InvalidPassphrase => "root backup passphrase is invalid",
            Self::InviteUsed => "invite has already been used",
            Self::InviteExpired => "invite has expired",
            Self::UnknownMember => "member is unknown",
            Self::Revoked => "member is revoked",
            Self::DelegationMisuse => "delegated credentials cannot perform this operation",
            Self::WrongMesh => "backup belongs to a different mesh",
            Self::CorruptLocalIdentity => "local mesh identity is corrupt",
            Self::NotRoot => "this machine is not the mesh root",
            Self::TransferInProgress => {
                "mesh root transfer is already in progress; registry is read-only until transfer completes"
            }
            Self::InvalidName(fault) => *fault,
        };
        f.write_str(text)
    }
}

impl std::error::Error for IdentityError {}

pub struct CredentialBytes(Vec<u8>);

impl CredentialBytes {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for CredentialBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialBytes")
            .field("bytes", &"<redacted>")
            .finish()
    }
}

impl std::fmt::Display for CredentialBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted credential>")
    }
}

pub struct DeviceIdentity {
    pkcs8: Vec<u8>,
    spki: Vec<u8>,
}

impl DeviceIdentity {
    fn generate() -> Result<Self, IdentityError> {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_| IdentityError::Crypto)?;
        Self::from_pkcs8(pkcs8.as_ref().to_vec())
    }

    fn from_pkcs8(pkcs8: Vec<u8>) -> Result<Self, IdentityError> {
        let key = Ed25519KeyPair::from_pkcs8(&pkcs8).map_err(|_| IdentityError::Malformed)?;
        Ok(Self {
            spki: spki_from_raw(key.public_key().as_ref()),
            pkcs8,
        })
    }

    pub fn load(dir: &Path) -> Result<Self, IdentityError> {
        Self::from_pkcs8(std::fs::read(dir.join(DEVICE_KEY_FILE)).map_err(|_| IdentityError::Io)?)
    }

    pub fn spki(&self) -> &[u8] {
        &self.spki
    }

    pub fn rustls_signing_key(
        &self,
    ) -> Result<std::sync::Arc<dyn rustls::sign::SigningKey>, IdentityError> {
        super::pqc_kx::pqc_ring_provider()
            .key_provider
            .load_private_key(
                rustls::pki_types::PrivatePkcs8KeyDer::from(self.pkcs8.clone()).into(),
            )
            .map_err(|_| IdentityError::Crypto)
    }

    pub(crate) fn sign(&self, message: &[u8]) -> Result<[u8; SIGNATURE_LEN], IdentityError> {
        let key = Ed25519KeyPair::from_pkcs8(&self.pkcs8).map_err(|_| IdentityError::Crypto)?;
        key.sign(message)
            .as_ref()
            .try_into()
            .map_err(|_| IdentityError::Crypto)
    }
}

impl std::fmt::Debug for DeviceIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceIdentity")
            .field("private_key", &"<redacted>")
            .finish()
    }
}

impl std::fmt::Display for DeviceIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted device identity>")
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Registry {
    version: u8,
    mesh_id: String,
    next_serial: u64,
    members: Vec<RegistryMember>,
    revoked: Vec<String>,
    used_invites: Vec<String>,
    #[serde(default)]
    redemptions: std::collections::BTreeMap<String, InviteRedemption>,
    #[serde(default)]
    issued_invites: Vec<IssuedInvite>,
    #[serde(default)]
    revoked_invites: Vec<String>,
}

impl Registry {
    fn fingerprint_revoked(&self, fingerprint: &str) -> bool {
        self.revoked
            .iter()
            .any(|entry| entry.eq_ignore_ascii_case(fingerprint))
    }

    fn device_revoked(&self, device_spki: &[u8]) -> bool {
        self.fingerprint_revoked(&fingerprint(device_spki))
            || self
                .revoked
                .iter()
                .any(|entry| entry.eq_ignore_ascii_case(&hex_encode(device_spki)))
    }

    fn check_device(&self, device_spki: &[u8]) -> Result<(), IdentityError> {
        if self.device_revoked(device_spki) {
            return Err(IdentityError::Revoked);
        }
        Ok(())
    }

    fn check_first_redemption(
        &self,
        root_spki: &[u8],
        peer: &VerifiedMember,
        now_ms: u64,
    ) -> Result<Option<CredentialBytes>, IdentityError> {
        self.check_device(&peer.spki)?;
        self.check_device(root_spki)?;
        self.check_device(
            peer.invite_delegate_spki
                .as_deref()
                .ok_or(IdentityError::Malformed)?,
        )?;
        let id = hex_encode(&peer.invite_id.ok_or(IdentityError::Malformed)?);
        if self
            .revoked_invites
            .iter()
            .any(|entry| entry.eq_ignore_ascii_case(&id))
        {
            return Err(IdentityError::Revoked);
        }
        if let Some(redemption) = self.redemptions.get(&id) {
            if !redemption
                .spki
                .eq_ignore_ascii_case(&hex_encode(&peer.spki))
            {
                return Err(IdentityError::InviteUsed);
            }
            let credential = hex_decode(&redemption.credential).ok_or(IdentityError::Malformed)?;
            match verify(root_spki, Some(&credential), &peer.spki, now_ms) {
                Ok(member) if member.kind == CredentialKind::Member => {
                    return Ok(Some(CredentialBytes(credential)));
                }
                Err(VerifyError::Expired) => return Err(IdentityError::InviteExpired),
                _ => return Err(IdentityError::Malformed),
            }
        }
        // Old registries/backups record use without a binding. Fail closed.
        if self
            .used_invites
            .iter()
            .any(|entry| entry.eq_ignore_ascii_case(&id))
        {
            return Err(IdentityError::InviteUsed);
        }
        Ok(None)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct InviteRedemption {
    spki: String,
    credential: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct IssuedInvite {
    id: String,
    not_after: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct RegistryMember {
    spki: String,
    name: String,
}

pub struct RootAuthority {
    dir: PathBuf,
    pkcs8: Vec<u8>,
    spki: Vec<u8>,
    registry: Registry,
}

#[cfg(unix)]
pub(super) struct RegistryLock(std::fs::File);

#[cfg(unix)]
impl RegistryLock {
    pub(super) fn acquire(dir: &Path) -> Result<Self, IdentityError> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let path = sibling_lock_path(dir, REGISTRY_LOCK_KIND)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|_| IdentityError::Io)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|_| IdentityError::Io)?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(IdentityError::Io);
        }
        Ok(Self(file))
    }
}

#[cfg(unix)]
impl Drop for RegistryLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        let _ = unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(not(unix))]
pub(super) struct RegistryLock {
    _file: std::fs::File,
}

#[cfg(not(unix))]
impl RegistryLock {
    pub(super) fn acquire(dir: &Path) -> Result<Self, IdentityError> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(sibling_lock_path(dir, REGISTRY_LOCK_KIND)?)
            .map_err(|_| IdentityError::Io)?;
        // Blocking exclusive lock, released when the handle closes.
        file.lock().map_err(|_| IdentityError::Io)?;
        Ok(Self { _file: file })
    }
}

pub(super) struct RootTransferGuard(#[allow(dead_code)] std::fs::File);

fn open_transfer_lock_file(
    dir: &Path,
    create: bool,
) -> Result<Option<std::fs::File>, IdentityError> {
    let path = sibling_lock_path(dir, TRANSFER_LOCK_KIND)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(create).truncate(false);
    #[cfg(unix)]
    if create {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = match opts.open(&path) {
        Ok(file) => file,
        Err(err) if !create && err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(IdentityError::Io),
    };
    #[cfg(unix)]
    if create {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|_| IdentityError::Io)?;
    }
    Ok(Some(file))
}

impl RootTransferGuard {
    fn try_acquire(dir: &Path) -> Result<Self, IdentityError> {
        let file = open_transfer_lock_file(dir, true)?.ok_or(IdentityError::Io)?;
        match file.try_lock() {
            Ok(()) => Ok(Self(file)),
            Err(std::fs::TryLockError::WouldBlock) => Err(IdentityError::TransferInProgress),
            Err(_) => Err(IdentityError::Io),
        }
    }
}

fn ensure_no_transfer_in_progress(dir: &Path) -> Result<(), IdentityError> {
    let Some(file) = open_transfer_lock_file(dir, false)? else {
        return Ok(());
    };
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(std::fs::TryLockError::WouldBlock) => Err(IdentityError::TransferInProgress),
        Err(_) => Err(IdentityError::Io),
    }
}

pub(super) fn begin_root_transfer(dir: &Path) -> Result<RootTransferGuard, IdentityError> {
    let _lock = RegistryLock::acquire(dir)?;
    if !root_key_present(dir) {
        return Err(IdentityError::NotRoot);
    }
    RootTransferGuard::try_acquire(dir)
}

impl std::fmt::Debug for RootAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RootAuthority")
            .field("private_key", &"<redacted>")
            .finish()
    }
}

impl std::fmt::Display for RootAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted root authority>")
    }
}

pub struct InitializedMesh {
    pub authority: RootAuthority,
    pub device: DeviceIdentity,
    pub credential: CredentialBytes,
}

/// Validated on-disk mesh identity. Callers must not reconstruct this from
/// private file names; use [`load_mesh`].
pub struct LoadedMesh {
    pub device: DeviceIdentity,
    pub presentation: CredentialBytes,
    pub root_spki: Vec<u8>,
    pub name: String,
    pub not_after: u64,
    pub kind: CredentialKind,
    pub dir: PathBuf,
    pub root: Option<RootAuthority>,
    /// The peer hints of the invite this device joined with; none on a root.
    pub invite_peers: Vec<String>,
}

impl std::fmt::Debug for LoadedMesh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LoadedMesh(<redacted identity>)")
    }
}

impl std::fmt::Display for LoadedMesh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted mesh identity>")
    }
}

#[derive(Debug)]
pub enum MeshIdentity {
    Absent,
    Corrupt(&'static str),
    Ready(Box<LoadedMesh>),
}

impl std::fmt::Debug for InitializedMesh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InitializedMesh(<redacted identity>)")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberInfo {
    pub spki: Vec<u8>,
    pub name: String,
}

#[derive(Clone)]
struct SignedStatement {
    payload: Vec<u8>,
    signature: Vec<u8>,
}

struct MemberPayload {
    mesh_id: [u8; 32],
    device_spki: Vec<u8>,
    device_name: String,
    not_before: u64,
    not_after: u64,
    serial: u64,
}

struct DelegationPayload {
    mesh_id: [u8; 32],
    delegate_spki: Vec<u8>,
    invite_id: [u8; 16],
    not_after: u64,
}

struct FirstPayload {
    mesh_id: [u8; 32],
    device_spki: Vec<u8>,
    device_name: String,
    not_before: u64,
    not_after: u64,
    invite_id: [u8; 16],
}

pub struct InviteToken(String);

impl InviteToken {
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for InviteToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InviteToken(<redacted>)")
    }
}

impl std::fmt::Display for InviteToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted invite token>")
    }
}

pub struct RootBackup(String);

impl RootBackup {
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    pub fn parse(text: &str) -> Self {
        Self(text.to_string())
    }
}

impl std::fmt::Debug for RootBackup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RootBackup(<redacted>)")
    }
}

impl std::fmt::Display for RootBackup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted root backup>")
    }
}

pub struct JoinedMesh {
    pub device: DeviceIdentity,
    pub credential: CredentialBytes,
    pub root_spki: Vec<u8>,
    pub peers: Vec<String>,
}

impl std::fmt::Debug for JoinedMesh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JoinedMesh(<redacted identity>)")
    }
}

struct InviteData {
    root_spki: Vec<u8>,
    delegation: SignedStatement,
    delegate_pkcs8: Vec<u8>,
    peers: Vec<String>,
}

#[derive(Serialize)]
struct TrustFile<'a> {
    version: u8,
    root_spki: String,
    peers: &'a [String],
}

#[derive(Serialize, Deserialize)]
struct StoredTrust {
    version: u8,
    root_spki: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    peers: Vec<String>,
}

impl RootAuthority {
    pub fn init(
        dir: &Path,
        device_name: &str,
        now_ms: u64,
        validity_ms: u64,
    ) -> Result<InitializedMesh, IdentityError> {
        if validity_ms == 0 || now_ms.checked_add(validity_ms).is_none() {
            return Err(IdentityError::InvalidValidity);
        }
        if let Some(fault) = device_name_fault(device_name) {
            return Err(IdentityError::InvalidName(fault));
        }
        if dir.try_exists().map_err(|_| IdentityError::Io)?
            && std::fs::read_dir(dir)
                .map_err(|_| IdentityError::Io)?
                .next()
                .is_some()
        {
            return Err(IdentityError::AlreadyInitialized);
        }
        let root_pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_| IdentityError::Crypto)?
            .as_ref()
            .to_vec();
        let root_key =
            Ed25519KeyPair::from_pkcs8(&root_pkcs8).map_err(|_| IdentityError::Crypto)?;
        let root_spki = spki_from_raw(root_key.public_key().as_ref());
        let device = DeviceIdentity::generate()?;
        let mesh_id = mesh_id(&root_spki);
        let payload = MemberPayload {
            mesh_id,
            device_spki: device.spki.clone(),
            device_name: device_name.to_string(),
            not_before: now_ms,
            not_after: now_ms + validity_ms,
            serial: 1,
        };
        let statement = sign_statement(&root_key, MEMBER_DOMAIN, encode_member(&payload)?)?;
        let credential = CredentialBytes(encode_member_bundle(&mesh_id, &statement));
        let registry = Registry {
            version: 1,
            mesh_id: hex_encode(&mesh_id),
            next_serial: 2,
            members: vec![RegistryMember {
                spki: hex_encode(&device.spki),
                name: device_name.to_string(),
            }],
            revoked: Vec::new(),
            used_invites: Vec::new(),
            redemptions: Default::default(),
            issued_invites: Vec::new(),
            revoked_invites: Vec::new(),
        };
        let registry_bytes = serde_json::to_vec(&registry).map_err(|_| IdentityError::Malformed)?;
        commit_identity_files(
            dir,
            &[
                (ROOT_KEY_FILE, root_pkcs8.as_slice()),
                (DEVICE_KEY_FILE, device.pkcs8.as_slice()),
                (REGISTRY_FILE, registry_bytes.as_slice()),
                (MEMBERSHIP_FILE, credential.as_bytes()),
            ],
        )?;
        Ok(InitializedMesh {
            authority: Self {
                dir: dir.to_path_buf(),
                pkcs8: root_pkcs8,
                spki: root_spki,
                registry,
            },
            device,
            credential,
        })
    }

    pub fn load(dir: &Path) -> Result<Self, IdentityError> {
        let pkcs8 = std::fs::read(dir.join(ROOT_KEY_FILE)).map_err(|_| IdentityError::Io)?;
        let registry: Registry = serde_json::from_slice(
            &std::fs::read(dir.join(REGISTRY_FILE)).map_err(|_| IdentityError::Io)?,
        )
        .map_err(|_| IdentityError::Malformed)?;
        let root = Ed25519KeyPair::from_pkcs8(&pkcs8).map_err(|_| IdentityError::Malformed)?;
        let spki = spki_from_raw(root.public_key().as_ref());
        validate_registry(&registry, &spki)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            pkcs8,
            spki,
            registry,
        })
    }

    /// Check a verified presentation against the current, validated root registry.
    pub(super) fn check_peer(
        dir: &Path,
        trusted_root: &[u8],
        peer: &VerifiedMember,
        known_member_required: bool,
        now_ms: u64,
    ) -> Result<(), IdentityError> {
        let _lock = RegistryLock::acquire(dir)?;
        let root = Self::load(dir)?;
        if root.spki != trusted_root {
            return Err(IdentityError::WrongMesh);
        }
        if peer.kind == CredentialKind::First {
            root.registry
                .check_first_redemption(trusted_root, peer, now_ms)?;
        } else {
            root.registry.check_device(&peer.spki)?;
        }
        if known_member_required
            && !root
                .registry
                .members
                .iter()
                .any(|member| hex_decode(&member.spki).as_deref() == Some(&peer.spki))
        {
            return Err(IdentityError::UnknownMember);
        }
        Ok(())
    }

    pub fn root_spki(&self) -> &[u8] {
        &self.spki
    }

    pub fn export_root_raw(&self) -> Result<(Vec<u8>, Vec<u8>), IdentityError> {
        let _lock = RegistryLock::acquire(&self.dir)?;
        let registry: Registry = serde_json::from_slice(
            &std::fs::read(self.dir.join(REGISTRY_FILE)).map_err(|_| IdentityError::Io)?,
        )
        .map_err(|_| IdentityError::Malformed)?;
        validate_registry(&registry, &self.spki)?;
        let registry_bytes = serde_json::to_vec(&registry).map_err(|_| IdentityError::Malformed)?;
        Ok((self.pkcs8.clone(), registry_bytes))
    }

    pub fn export_root(&self, passphrase: &str) -> Result<RootBackup, IdentityError> {
        if passphrase.is_empty() {
            return Err(IdentityError::InvalidPassphrase);
        }
        let (pkcs8, registry) = self.export_root_raw()?;
        encrypt_root_backup(&pkcs8, &registry, passphrase)
    }

    pub fn import_root(
        dir: &Path,
        backup: &RootBackup,
        passphrase: &str,
    ) -> Result<Self, IdentityError> {
        if passphrase.is_empty() {
            return Err(IdentityError::InvalidPassphrase);
        }
        if dir.join(ROOT_KEY_FILE).exists() || dir.join(REGISTRY_FILE).exists() {
            return Err(IdentityError::AlreadyInitialized);
        }
        let (pkcs8, registry) = decrypt_root_backup(backup, passphrase)?;
        let root = Ed25519KeyPair::from_pkcs8(&pkcs8).map_err(|_| IdentityError::Malformed)?;
        let spki = spki_from_raw(root.public_key().as_ref());
        validate_registry(&registry, &spki)?;
        let registry_bytes = serde_json::to_vec(&registry).map_err(|_| IdentityError::Malformed)?;
        commit_identity_files(
            dir,
            &[
                (ROOT_KEY_FILE, pkcs8.as_slice()),
                (REGISTRY_FILE, registry_bytes.as_slice()),
            ],
        )?;
        Ok(Self {
            dir: dir.to_path_buf(),
            pkcs8,
            spki,
            registry,
        })
    }

    pub fn admit_first(
        &mut self,
        presented: &[u8],
        tls_spki: &[u8],
        now_ms: u64,
        validity_ms: u64,
    ) -> Result<CredentialBytes, IdentityError> {
        let verified = verify(&self.spki, Some(presented), tls_spki, now_ms).map_err(|error| {
            if matches!(error, VerifyError::DelegationExpired | VerifyError::Expired) {
                IdentityError::InviteExpired
            } else {
                IdentityError::Malformed
            }
        })?;
        if verified.kind != CredentialKind::First {
            return Err(IdentityError::DelegationMisuse);
        }
        let invite_id = hex_encode(&verified.invite_id.ok_or(IdentityError::Malformed)?);
        let _lock = RegistryLock::acquire(&self.dir)?;
        ensure_no_transfer_in_progress(&self.dir)?;
        self.reload_registry()?;
        if let Some(credential) = self
            .registry
            .check_first_redemption(&self.spki, &verified, now_ms)?
        {
            return Ok(credential);
        }
        // The name is the one the device wrote into its invite credential.
        if let Some(fault) = device_name_fault(&verified.name) {
            return Err(IdentityError::InvalidName(fault));
        }
        let spki = hex_encode(&verified.spki);
        if let Some(member) = self
            .registry
            .members
            .iter_mut()
            .find(|member| member.spki == spki)
        {
            member.name = verified.name.clone();
        } else {
            self.registry.members.push(RegistryMember {
                spki: spki.clone(),
                name: verified.name.clone(),
            });
        }
        let credential = self.issue_member(&verified.spki, &verified.name, now_ms, validity_ms)?;
        // Publish use and the exact outcome in the same atomic registry write.
        self.registry.used_invites.push(invite_id.clone());
        self.registry.redemptions.insert(
            invite_id,
            InviteRedemption {
                spki,
                credential: hex_encode(credential.as_bytes()),
            },
        );
        self.persist_registry()?;
        Ok(credential)
    }

    pub fn renew(
        &mut self,
        presented: &[u8],
        tls_spki: &[u8],
        now_ms: u64,
        validity_ms: u64,
    ) -> Result<CredentialBytes, IdentityError> {
        if presented.first().copied() == Some(FIRST_BUNDLE_KIND) {
            return Err(IdentityError::DelegationMisuse);
        }
        let (claimed_mesh, statement) =
            parse_member_bundle(presented).map_err(|_| IdentityError::Malformed)?;
        if claimed_mesh != mesh_id(&self.spki) {
            return Err(IdentityError::Malformed);
        }
        verify_statement(&self.spki, MEMBER_DOMAIN, &statement)
            .map_err(|_| IdentityError::Malformed)?;
        let member = parse_member(&statement.payload).map_err(|_| IdentityError::Malformed)?;
        if member.device_spki != tls_spki {
            return Err(IdentityError::Malformed);
        }
        let spki = hex_encode(&member.device_spki);
        let _lock = RegistryLock::acquire(&self.dir)?;
        ensure_no_transfer_in_progress(&self.dir)?;
        self.reload_registry()?;
        let known = self
            .registry
            .members
            .iter()
            .find(|candidate| candidate.spki == spki)
            .ok_or(IdentityError::UnknownMember)?;
        self.registry.check_device(&member.device_spki)?;
        let name = known.name.clone();
        let credential = self.issue_member(&member.device_spki, &name, now_ms, validity_ms)?;
        self.persist_registry()?;
        Ok(credential)
    }

    pub fn issue_for(
        &mut self,
        device_spki: &[u8],
        now_ms: u64,
        validity_ms: u64,
    ) -> Result<CredentialBytes, IdentityError> {
        let spki = hex_encode(device_spki);
        let _lock = RegistryLock::acquire(&self.dir)?;
        ensure_no_transfer_in_progress(&self.dir)?;
        self.reload_registry()?;
        self.registry.check_device(device_spki)?;
        let name = self
            .registry
            .members
            .iter()
            .find(|member| member.spki == spki)
            .ok_or(IdentityError::UnknownMember)?
            .name
            .clone();
        let credential = self.issue_member(device_spki, &name, now_ms, validity_ms)?;
        self.persist_registry()?;
        Ok(credential)
    }

    pub fn find_spki_for_fingerprint(&self, wanted: &str) -> Result<Vec<u8>, IdentityError> {
        let _lock = RegistryLock::acquire(&self.dir)?;
        let registry: Registry = serde_json::from_slice(
            &std::fs::read(self.dir.join(REGISTRY_FILE)).map_err(|_| IdentityError::Io)?,
        )
        .map_err(|_| IdentityError::Malformed)?;
        for member in &registry.members {
            let spki = hex_decode(&member.spki).ok_or(IdentityError::Malformed)?;
            if fingerprint(&spki).eq_ignore_ascii_case(wanted) {
                return Ok(spki);
            }
        }
        Err(IdentityError::UnknownMember)
    }

    pub fn resolve_member_fingerprint(&mut self, query: &str) -> Result<String, String> {
        let wanted = query.trim().to_ascii_lowercase();
        if wanted.is_empty() {
            return Err("device name or fingerprint is required".into());
        }
        if is_fingerprint(&wanted) {
            return Ok(wanted);
        }
        let _lock = RegistryLock::acquire(&self.dir).map_err(|e| e.to_string())?;
        self.reload_registry().map_err(|e| e.to_string())?;
        let mut matches = Vec::new();
        for member in &self.registry.members {
            let Some(spki) = hex_decode(&member.spki) else {
                continue;
            };
            let fp = fingerprint(&spki);
            if member.name.eq_ignore_ascii_case(query.trim()) || fp.starts_with(&wanted) {
                matches.push((fp, member.name.clone()));
            }
        }
        match matches.len() {
            0 => Err(format!(
                "unknown device {query:?}; pass a member name or 64-hex fingerprint"
            )),
            1 => Ok(matches.into_iter().next().unwrap().0),
            _ => Err(format!(
                "ambiguous device {query:?}: pass a fingerprint; candidates: {}",
                matches
                    .iter()
                    // A name is whatever its device joined under: it is
                    // printed without anything that could redraw a terminal.
                    .map(|(fp, name)| {
                        format!(
                            "{} ({})",
                            super::transport::sanitise_peer_name(name),
                            &fp[..12]
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    /// Give a registered device another name. `query` is a member name or a
    /// fingerprint. Returns the device's fingerprint and its former name.
    /// Every credential issued to the device from now on carries the new
    /// name; the one it holds keeps the former name until it is replaced.
    pub fn rename_member(&mut self, query: &str, name: &str) -> Result<(String, String), String> {
        if let Some(fault) = device_name_fault(name) {
            return Err(fault.into());
        }
        let wanted = self.resolve_member_fingerprint(query)?;
        let _lock = RegistryLock::acquire(&self.dir).map_err(|e| e.to_string())?;
        ensure_no_transfer_in_progress(&self.dir).map_err(|e| e.to_string())?;
        self.reload_registry().map_err(|e| e.to_string())?;
        let members = &self.registry.members;
        let index = members
            .iter()
            .position(|member| {
                hex_decode(&member.spki).is_some_and(|spki| fingerprint(&spki) == wanted)
            })
            .ok_or_else(|| {
                format!("unknown device {query:?}; pass a member name or 64-hex fingerprint")
            })?;
        let short = &wanted[..12];
        let former = members[index].name.clone();
        // An earlier version stored any name a device joined under: it is
        // printed without anything that could redraw a terminal.
        let shown = super::transport::sanitise_peer_name(&former);
        if hex_decode(&members[index].spki).is_some_and(|spki| self.registry.device_revoked(&spki))
        {
            return Err(format!("device {short} ({shown}) is revoked"));
        }
        if former == name {
            return Err(format!("device {short} is already named {shown}"));
        }
        self.registry.members[index].name = name.to_string();
        self.persist_registry().map_err(|e| e.to_string())?;
        Ok((wanted, former))
    }

    pub fn revoke(&mut self, device_spki: &[u8]) -> Result<(), IdentityError> {
        raw_from_spki(device_spki).ok_or(IdentityError::Malformed)?;
        self.revoke_fingerprint(&fingerprint(device_spki))
    }

    pub fn revoke_fingerprint(&mut self, wanted: &str) -> Result<(), IdentityError> {
        if !is_fingerprint(wanted) {
            return Err(IdentityError::Malformed);
        }
        let _lock = RegistryLock::acquire(&self.dir)?;
        ensure_no_transfer_in_progress(&self.dir)?;
        self.reload_registry()?;
        let wanted = wanted.to_ascii_lowercase();
        if !self.registry.fingerprint_revoked(&wanted) {
            self.registry.revoked.push(wanted.clone());
            self.persist_registry()?;
        }
        remove_issued_under_lock(&self.dir, &wanted, &_lock)
    }

    pub fn revoke_invite(&mut self, invite_id: &str) -> Result<(), IdentityError> {
        let id = invite_id.to_ascii_lowercase();
        if hex_decode(&id).filter(|bytes| bytes.len() == 16).is_none() {
            return Err(IdentityError::Malformed);
        }
        let _lock = RegistryLock::acquire(&self.dir)?;
        ensure_no_transfer_in_progress(&self.dir)?;
        self.reload_registry()?;
        if !self
            .registry
            .revoked_invites
            .iter()
            .any(|entry| entry == &id)
        {
            self.registry.revoked_invites.push(id);
            self.persist_registry()?;
        }
        Ok(())
    }

    /// Relay targets and senders already have a verified Member chain. If
    /// this host owns the root, also honor its current revocation registry.
    pub(in crate::intercom) fn relay_peer_permission(
        dir: &Path,
        trusted_root: &[u8],
        device_spki: &[u8],
    ) -> Result<bool, IdentityError> {
        if !dir
            .join(ROOT_KEY_FILE)
            .try_exists()
            .map_err(|_| IdentityError::Io)?
        {
            return Ok(true);
        }
        let root = Self::load(dir)?;
        if root.root_spki() != trusted_root {
            return Ok(false);
        }
        root.is_revoked(device_spki).map(|revoked| !revoked)
    }

    pub fn is_revoked(&self, device_spki: &[u8]) -> Result<bool, IdentityError> {
        raw_from_spki(device_spki).ok_or(IdentityError::Malformed)?;
        let _lock = RegistryLock::acquire(&self.dir)?;
        let registry: Registry = serde_json::from_slice(
            &std::fs::read(self.dir.join(REGISTRY_FILE)).map_err(|_| IdentityError::Io)?,
        )
        .map_err(|_| IdentityError::Malformed)?;
        validate_registry(&registry, &self.spki)?;
        Ok(registry.device_revoked(device_spki))
    }

    /// The fingerprints of the devices the registry revokes.
    pub fn revoked_devices(&self) -> std::collections::HashSet<String> {
        let entries = self.registry.revoked.iter();
        entries.map(|entry| super::peers::device_fingerprint(entry)).collect()
    }

    /// The name the registry holds for a device, unless it is revoked.
    pub fn member_name(&self, device_spki: &[u8]) -> Option<String> {
        self.list()
            .into_iter()
            .find(|member| member.spki == device_spki)
            .map(|member| member.name)
    }

    pub fn list(&self) -> Vec<MemberInfo> {
        self.registry
            .members
            .iter()
            .filter_map(|member| {
                let spki = hex_decode(&member.spki)?;
                if self.registry.device_revoked(&spki) {
                    return None;
                }
                Some(MemberInfo {
                    spki,
                    name: member.name.clone(),
                })
            })
            .collect()
    }

    fn register_restored_device(
        &mut self,
        device_spki: &[u8],
        name: &str,
        now_ms: u64,
        validity_ms: u64,
    ) -> Result<CredentialBytes, IdentityError> {
        self.registry.check_device(device_spki)?;
        let spki = hex_encode(device_spki);
        let name = if let Some(member) = self
            .registry
            .members
            .iter()
            .find(|m| m.spki.eq_ignore_ascii_case(&spki))
        {
            member.name.clone()
        } else {
            self.registry.members.push(RegistryMember {
                spki,
                name: name.to_string(),
            });
            name.to_string()
        };
        self.issue_member(device_spki, &name, now_ms, validity_ms)
    }

    fn issue_member(
        &mut self,
        device_spki: &[u8],
        device_name: &str,
        now_ms: u64,
        validity_ms: u64,
    ) -> Result<CredentialBytes, IdentityError> {
        if validity_ms == 0 || now_ms.checked_add(validity_ms).is_none() {
            return Err(IdentityError::InvalidValidity);
        }
        if device_name.is_empty() || device_name.len() > u16::MAX as usize {
            return Err(IdentityError::Malformed);
        }
        raw_from_spki(device_spki).ok_or(IdentityError::Malformed)?;
        let serial = self.registry.next_serial;
        self.registry.next_serial = self
            .registry
            .next_serial
            .checked_add(1)
            .ok_or(IdentityError::InvalidValidity)?;
        let payload = MemberPayload {
            mesh_id: mesh_id(&self.spki),
            device_spki: device_spki.to_vec(),
            device_name: device_name.to_string(),
            not_before: now_ms,
            not_after: now_ms + validity_ms,
            serial,
        };
        let root = Ed25519KeyPair::from_pkcs8(&self.pkcs8).map_err(|_| IdentityError::Crypto)?;
        let statement = sign_statement(&root, MEMBER_DOMAIN, encode_member(&payload)?)?;
        Ok(CredentialBytes(encode_member_bundle(
            &payload.mesh_id,
            &statement,
        )))
    }

    /// State, signed with the root key, that the device of `device_spki` is
    /// the root of this mesh. See [`RootDevice`].
    pub fn sign_root_device(
        &self,
        device_spki: &[u8],
        issued_at: u64,
        validity_ms: u64,
    ) -> Result<Vec<u8>, IdentityError> {
        let not_after = issued_at
            .checked_add(validity_ms)
            .filter(|_| validity_ms > 0)
            .ok_or(IdentityError::InvalidValidity)?;
        let mut payload = vec![ROOT_DEVICE_PAYLOAD_VERSION];
        payload.extend_from_slice(&mesh_id(&self.spki));
        payload.extend_from_slice(&mesh_id(device_spki));
        payload.extend_from_slice(&issued_at.to_be_bytes());
        payload.extend_from_slice(&not_after.to_be_bytes());
        let root = Ed25519KeyPair::from_pkcs8(&self.pkcs8).map_err(|_| IdentityError::Crypto)?;
        let statement = sign_statement(&root, ROOT_DEVICE_DOMAIN, payload)?;
        Ok(encode_statement(&statement))
    }

    fn reload_registry(&mut self) -> Result<(), IdentityError> {
        let registry: Registry = serde_json::from_slice(
            &std::fs::read(self.dir.join(REGISTRY_FILE)).map_err(|_| IdentityError::Io)?,
        )
        .map_err(|_| IdentityError::Malformed)?;
        validate_registry(&registry, &self.spki)?;
        self.registry = registry;
        Ok(())
    }

    fn persist_registry(&self) -> Result<(), IdentityError> {
        private_write(
            &self.dir.join(REGISTRY_FILE),
            &serde_json::to_vec(&self.registry).map_err(|_| IdentityError::Malformed)?,
        )
    }

    pub fn create_invite(
        &mut self,
        now_ms: u64,
        validity_ms: u64,
        peers: Vec<String>,
    ) -> Result<InviteToken, IdentityError> {
        if validity_ms == 0 || now_ms.checked_add(validity_ms).is_none() {
            return Err(IdentityError::InvalidValidity);
        }
        if peers.len() > u16::MAX as usize
            || peers.iter().any(|peer| peer.len() > u16::MAX as usize)
        {
            return Err(IdentityError::Malformed);
        }
        let delegate_pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_| IdentityError::Crypto)?
            .as_ref()
            .to_vec();
        let delegate =
            Ed25519KeyPair::from_pkcs8(&delegate_pkcs8).map_err(|_| IdentityError::Crypto)?;
        let mut invite_id = [0u8; 16];
        SystemRandom::new()
            .fill(&mut invite_id)
            .map_err(|_| IdentityError::Crypto)?;
        let payload = DelegationPayload {
            mesh_id: mesh_id(&self.spki),
            delegate_spki: spki_from_raw(delegate.public_key().as_ref()),
            invite_id,
            not_after: now_ms + validity_ms,
        };
        let root = Ed25519KeyPair::from_pkcs8(&self.pkcs8).map_err(|_| IdentityError::Crypto)?;
        let delegation = sign_statement(&root, DELEGATION_DOMAIN, encode_delegation(&payload)?)?;
        let bytes = encode_invite(&InviteData {
            root_spki: self.spki.clone(),
            delegation,
            delegate_pkcs8,
            peers,
        })?;
        let _lock = RegistryLock::acquire(&self.dir)?;
        ensure_no_transfer_in_progress(&self.dir)?;
        self.reload_registry()?;
        self.registry.issued_invites.push(IssuedInvite {
            id: hex_encode(&invite_id),
            not_after: payload.not_after,
        });
        self.persist_registry()?;
        Ok(InviteToken(format!(
            "{INVITE_PREFIX}{}",
            hex_encode(&bytes)
        )))
    }

    pub fn last_invite_id(&self) -> Option<String> {
        self.registry
            .issued_invites
            .last()
            .map(|invite| invite.id.clone())
    }
}

pub fn join_local(
    dir: &Path,
    token: &str,
    device_name: &str,
    now_ms: u64,
) -> Result<JoinedMesh, IdentityError> {
    if dir.join(DEVICE_KEY_FILE).exists() || dir.join(MEMBERSHIP_FILE).exists() {
        return Err(IdentityError::AlreadyInitialized);
    }
    if let Some(fault) = device_name_fault(device_name) {
        return Err(IdentityError::InvalidName(fault));
    }
    let invite = parse_invite(token)?;
    let delegation =
        verify_delegation(&invite.root_spki, &invite.delegation, now_ms).map_err(|error| {
            match error {
                VerifyError::DelegationExpired => IdentityError::InviteExpired,
                _ => IdentityError::Malformed,
            }
        })?;
    let delegate =
        Ed25519KeyPair::from_pkcs8(&invite.delegate_pkcs8).map_err(|_| IdentityError::Malformed)?;
    if spki_from_raw(delegate.public_key().as_ref()) != delegation.delegate_spki {
        return Err(IdentityError::Malformed);
    }
    let device = DeviceIdentity::generate()?;
    let first = FirstPayload {
        mesh_id: delegation.mesh_id,
        device_spki: device.spki.clone(),
        device_name: device_name.to_string(),
        not_before: now_ms,
        not_after: delegation.not_after,
        invite_id: delegation.invite_id,
    };
    if first.not_before >= first.not_after {
        return Err(IdentityError::InviteExpired);
    }
    let first_statement = sign_statement(&delegate, FIRST_DOMAIN, encode_first(&first)?)?;
    let credential = CredentialBytes(encode_first_bundle(
        &delegation.mesh_id,
        &invite.delegation,
        &first_statement,
    ));
    let trust = serde_json::to_vec(&TrustFile {
        version: 1,
        root_spki: hex_encode(&invite.root_spki),
        peers: &invite.peers,
    })
    .map_err(|_| IdentityError::Malformed)?;
    commit_identity_files(
        dir,
        &[
            (DEVICE_KEY_FILE, device.pkcs8.as_slice()),
            (MEMBERSHIP_FILE, credential.as_bytes()),
            (TRUST_FILE, trust.as_slice()),
        ],
    )?;
    Ok(JoinedMesh {
        device,
        credential,
        root_spki: invite.root_spki,
        peers: invite.peers,
    })
}

fn identity_marker_present(dir: &Path) -> bool {
    [
        DEVICE_KEY_FILE,
        MEMBERSHIP_FILE,
        TRUST_FILE,
        ROOT_KEY_FILE,
        REGISTRY_FILE,
    ]
    .iter()
    .any(|name| dir.join(name).exists())
}

/// Returns true when local mesh credentials or root authority exist under `state_dir/mesh`.
pub fn has_mesh_identity(state_dir: &Path) -> bool {
    let dir = state_dir.join("mesh");
    dir.join(MEMBERSHIP_FILE).exists() || dir.join(ROOT_KEY_FILE).exists()
}

fn membership_fields(
    bytes: &[u8],
) -> Result<(Vec<u8>, String, u64, CredentialKind), IdentityError> {
    match bytes.first().copied() {
        Some(MEMBER_BUNDLE_KIND) => {
            let (_, statement) =
                parse_member_bundle(bytes).map_err(|_| IdentityError::Malformed)?;
            let payload = parse_member(&statement.payload).map_err(|_| IdentityError::Malformed)?;
            Ok((
                payload.device_spki,
                payload.device_name,
                payload.not_after,
                CredentialKind::Member,
            ))
        }
        Some(FIRST_BUNDLE_KIND) => {
            let (_, _, statement) =
                parse_first_bundle(bytes).map_err(|_| IdentityError::Malformed)?;
            let payload = parse_first(&statement.payload).map_err(|_| IdentityError::Malformed)?;
            Ok((
                payload.device_spki,
                payload.device_name,
                payload.not_after,
                CredentialKind::First,
            ))
        }
        _ => Err(IdentityError::Malformed),
    }
}

fn sweep_leaving_dirs(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let text = name.to_string_lossy();
        if text.starts_with(".mesh-leaving-") && entry.path().is_dir() {
            eprintln!(
                "removing leftover mesh directory {}",
                entry.path().display()
            );
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Load the local mesh identity as one snapshot. Missing files are [`MeshIdentity::Absent`];
/// a partial or unreadable set is [`MeshIdentity::Corrupt`] and is never repaired.
pub fn load_mesh(dir: &Path) -> MeshIdentity {
    if let Some(parent) = dir.parent() {
        sweep_leaving_dirs(parent);
    }
    if !identity_marker_present(dir) {
        return MeshIdentity::Absent;
    }
    let load = (|| -> Result<LoadedMesh, IdentityError> {
        let device = DeviceIdentity::load(dir)?;
        let presentation = CredentialBytes(
            std::fs::read(dir.join(MEMBERSHIP_FILE)).map_err(|_| IdentityError::Io)?,
        );
        let (device_spki, name, not_after, kind) = membership_fields(presentation.as_bytes())?;
        if device_spki != device.spki {
            return Err(IdentityError::Malformed);
        }
        let root = if dir.join(ROOT_KEY_FILE).exists() {
            Some(RootAuthority::load(dir)?)
        } else {
            None
        };
        let (root_spki, invite_peers) = if let Some(root) = &root {
            (root.root_spki().to_vec(), Vec::new())
        } else {
            let trust: StoredTrust = serde_json::from_slice(
                &std::fs::read(dir.join(TRUST_FILE)).map_err(|_| IdentityError::Io)?,
            )
            .map_err(|_| IdentityError::Malformed)?;
            if trust.version != 1 {
                return Err(IdentityError::Malformed);
            }
            (
                hex_decode(&trust.root_spki).ok_or(IdentityError::Malformed)?,
                trust.peers,
            )
        };
        Ok(LoadedMesh {
            device,
            presentation,
            root_spki,
            name,
            not_after,
            kind,
            dir: dir.to_path_buf(),
            root,
            invite_peers,
        })
    })();
    match load {
        Ok(loaded) => MeshIdentity::Ready(Box::new(loaded)),
        Err(IdentityError::Io) => MeshIdentity::Corrupt("unreadable mesh identity"),
        Err(_) => MeshIdentity::Corrupt("malformed mesh identity"),
    }
}

pub fn root_key_present(dir: &Path) -> bool {
    dir.join(ROOT_KEY_FILE).exists()
}

/// Replace `mesh-membership.bin` with a newer root-issued Member credential.
pub fn install_own_member(
    dir: &Path,
    trusted_root: &[u8],
    device_spki: &[u8],
    presented: &[u8],
    now_ms: u64,
    current_not_after: u64,
) -> Result<(Vec<u8>, u64), IdentityError> {
    let verified = verify(trusted_root, Some(presented), device_spki, now_ms)
        .map_err(|_| IdentityError::Malformed)?;
    if verified.kind != CredentialKind::Member || verified.not_after <= current_not_after {
        return Err(IdentityError::Malformed);
    }
    let _lock = RegistryLock::acquire(dir)?;
    if DeviceIdentity::load(dir)?.spki() != device_spki {
        return Err(IdentityError::Io);
    }
    private_write(&dir.join(MEMBERSHIP_FILE), presented)?;
    Ok((presented.to_vec(), verified.not_after))
}

#[derive(Serialize, Deserialize, Default)]
struct IssuedFile {
    version: u32,
    credentials: std::collections::BTreeMap<String, String>,
}

pub fn load_issued(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let Ok(bytes) = std::fs::read(dir.join(ISSUED_FILE)) else {
        return Default::default();
    };
    let Ok(file) = serde_json::from_slice::<IssuedFile>(&bytes) else {
        return Default::default();
    };
    if file.version != 1 {
        return Default::default();
    }
    file.credentials
        .into_iter()
        .filter_map(|(fp, hex)| hex_decode(&hex).map(|bytes| (fp, bytes)))
        .collect()
}

pub fn store_issued(dir: &Path, fingerprint: &str, presented: &[u8]) -> Result<(), IdentityError> {
    store_latest_issued(dir, fingerprint, presented).map(|_| ())
}

/// Store a root-issued credential without rolling back a newer cached member.
pub(super) fn store_latest_issued(
    dir: &Path,
    fingerprint: &str,
    presented: &[u8],
) -> Result<Vec<u8>, IdentityError> {
    // Do not acquire a lock on behalf of an already removed root.
    if !root_key_present(dir) {
        return Err(IdentityError::NotInitialized);
    }
    let _lock = RegistryLock::acquire(dir)?;
    // Check again under the lock in case leave or revocation won the race.
    let root = RootAuthority::load(dir)?;
    if root.registry.fingerprint_revoked(fingerprint) {
        return Err(IdentityError::Revoked);
    }
    let mut file = match std::fs::read(dir.join(ISSUED_FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => IssuedFile {
            version: 1,
            credentials: Default::default(),
        },
    };
    let fp = fingerprint.to_ascii_lowercase();
    let verified = |bytes: &[u8]| {
        verify_member_ignore_expiry(root.root_spki(), bytes, &[])
            .ok()
            .filter(|member| self::fingerprint(&member.spki) == fp)
    };
    if let Some(old) = file.credentials.get(&fp).and_then(|hex| hex_decode(hex)) {
        if old == presented
            || verified(&old)
                .zip(verified(presented))
                .is_some_and(|(old, new)| old.not_after >= new.not_after)
        {
            return Ok(old);
        }
    }
    file.version = 1;
    file.credentials.insert(fp, hex_encode(presented));
    private_write(
        &dir.join(ISSUED_FILE),
        &serde_json::to_vec(&file).map_err(|_| IdentityError::Malformed)?,
    )?;
    Ok(presented.to_vec())
}

pub(super) fn issued_member_expiry(presented: &[u8]) -> Option<u64> {
    let (_, statement) = parse_member_bundle(presented).ok()?;
    Some(parse_member(&statement.payload).ok()?.not_after)
}

/// The device name a Member credential carries.
pub(super) fn issued_member_name(presented: &[u8]) -> Option<String> {
    let (_, statement) = parse_member_bundle(presented).ok()?;
    Some(parse_member(&statement.payload).ok()?.device_name)
}

fn remove_issued_under_lock(
    dir: &Path,
    fingerprint: &str,
    _lock: &RegistryLock,
) -> Result<(), IdentityError> {
    let path = dir.join(ISSUED_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(IdentityError::Io),
    };
    let mut file: IssuedFile = serde_json::from_slice(&bytes).unwrap_or_default();
    file.version = 1;
    file.credentials
        .retain(|key, _| !key.eq_ignore_ascii_case(fingerprint));
    private_write(
        &path,
        &serde_json::to_vec(&file).map_err(|_| IdentityError::Malformed)?,
    )
}

/// Remove the mesh identity directory atomically: rename, then delete.
pub(super) fn forget_mesh(dir: &Path, _lock: &RegistryLock) -> Result<(), IdentityError> {
    let parent = dir.parent().ok_or(IdentityError::Io)?;
    let staging = parent.join(format!(".mesh-leaving-{}", uuid::Uuid::new_v4()));
    std::fs::rename(dir, &staging).map_err(|_| IdentityError::Io)?;
    match std::fs::remove_dir_all(&staging) {
        Ok(()) => {}
        // A concurrent load may already have swept the renamed directory.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(IdentityError::Io),
    }
    sweep_leaving_dirs(parent);
    Ok(())
}

/// `mesh leave` keeps the identity it takes away in `mesh-left-<epoch ms>`,
/// next to the mesh directory. Nothing loads an identity from there.
const LEFT_PREFIX: &str = "mesh-left-";

/// The identities that `mesh leave` kept, with the time of each, newest first.
pub fn left_identities(state_dir: &Path) -> Vec<(u64, PathBuf)> {
    let mut kept: Vec<(u64, PathBuf)> = std::fs::read_dir(state_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let left_at = entry.file_name().to_str()?.strip_prefix(LEFT_PREFIX)?.parse().ok()?;
            entry.file_type().ok()?.is_dir().then(|| (left_at, entry.path()))
        })
        .collect();
    kept.sort_unstable_by(|a, b| b.cmp(a));
    kept
}

/// Take the identity out of use but keep it, readable by its owner only.
/// The one kept before is deleted once this one is in its place.
pub(super) fn set_mesh_aside(
    dir: &Path,
    _lock: &RegistryLock,
    now_ms: u64,
) -> Result<PathBuf, IdentityError> {
    let parent = dir.parent().ok_or(IdentityError::Io)?;
    let earlier = left_identities(parent);
    // Never the name of one that is there: two may be left within a millisecond.
    let left_at = earlier.first().map_or(now_ms, |(last, _)| now_ms.max(last + 1));
    let kept = parent.join(format!("{LEFT_PREFIX}{left_at}"));
    private_dir(dir)?;
    std::fs::rename(dir, &kept).map_err(|_| IdentityError::Io)?;
    sync_directory(parent)?;
    for (_, old) in earlier {
        if let Err(error) = std::fs::remove_dir_all(&old) {
            eprintln!("could not remove {}: {error}", old.display());
        }
    }
    Ok(kept)
}

/// Restore a root backup. Reuse a same-mesh device key and name, or provision
/// a new device in a clean home; issue a fresh Member credential either way.
pub fn restore_root(
    dir: &Path,
    backup: &RootBackup,
    passphrase: &str,
    device_name: &str,
    now_ms: u64,
    validity_ms: u64,
) -> Result<RootAuthority, IdentityError> {
    if passphrase.is_empty() {
        return Err(IdentityError::InvalidPassphrase);
    }
    let (pkcs8, registry) = decrypt_root_backup(backup, passphrase)?;
    let root = Ed25519KeyPair::from_pkcs8(&pkcs8).map_err(|_| IdentityError::Malformed)?;
    let spki = spki_from_raw(root.public_key().as_ref());
    validate_registry(&registry, &spki)?;
    match load_mesh(dir) {
        MeshIdentity::Ready(loaded) if loaded.root_spki != spki => Err(IdentityError::WrongMesh),
        MeshIdentity::Ready(loaded) if loaded.root.is_some() => {
            Err(IdentityError::AlreadyInitialized)
        }
        MeshIdentity::Ready(_) => {
            let _lock = RegistryLock::acquire(dir)?;
            let MeshIdentity::Ready(loaded) = load_mesh(dir) else {
                return Err(IdentityError::CorruptLocalIdentity);
            };
            if loaded.root_spki != spki {
                return Err(IdentityError::WrongMesh);
            }
            if loaded.root.is_some() {
                return Err(IdentityError::AlreadyInitialized);
            }
            let root_path = dir.join(ROOT_KEY_FILE);
            let registry_path = dir.join(REGISTRY_FILE);
            let membership_path = dir.join(MEMBERSHIP_FILE);
            // A registry without the last-published root key is an
            // interrupted restore. Validate the surviving device/trust above
            // and overwrite the incomplete publication from the backup.
            match std::fs::symlink_metadata(&root_path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(IdentityError::Io),
                Ok(_) => return Err(IdentityError::CorruptLocalIdentity),
            }
            let mut authority = RootAuthority {
                dir: dir.to_path_buf(),
                pkcs8,
                spki,
                registry,
            };
            let credential = authority.register_restored_device(
                loaded.device.spki(),
                &loaded.name,
                now_ms,
                validity_ms,
            )?;
            let registry_bytes =
                serde_json::to_vec(&authority.registry).map_err(|_| IdentityError::Malformed)?;
            // Publish the root marker last. If any write fails, keep the
            // previous non-root identity and remove any partial root state.
            let result = (|| {
                private_write(&registry_path, &registry_bytes)?;
                private_write(&membership_path, credential.as_bytes())?;
                private_write(&root_path, &authority.pkcs8)
            })();
            if let Err(error) = result {
                let _ = std::fs::remove_file(&root_path);
                let _ = std::fs::remove_file(&registry_path);
                let _ = private_write(&membership_path, loaded.presentation.as_bytes());
                return Err(error);
            }
            Ok(authority)
        }
        MeshIdentity::Absent => {
            // The device is new to the mesh and is named here. One that is a
            // member already keeps its name, whatever version gave it.
            if let Some(fault) = device_name_fault(device_name) {
                return Err(IdentityError::InvalidName(fault));
            }
            let mut authority = RootAuthority {
                dir: dir.to_path_buf(),
                pkcs8: pkcs8.clone(),
                spki: spki.clone(),
                registry,
            };
            let device = DeviceIdentity::generate()?;
            let credential = authority.register_restored_device(
                device.spki(),
                device_name,
                now_ms,
                validity_ms,
            )?;
            let registry_bytes =
                serde_json::to_vec(&authority.registry).map_err(|_| IdentityError::Malformed)?;
            commit_identity_files(
                dir,
                &[
                    (ROOT_KEY_FILE, pkcs8.as_slice()),
                    (REGISTRY_FILE, registry_bytes.as_slice()),
                    (DEVICE_KEY_FILE, device.pkcs8.as_slice()),
                    (MEMBERSHIP_FILE, credential.as_bytes()),
                ],
            )?;
            Ok(authority)
        }
        MeshIdentity::Corrupt(_) => Err(IdentityError::CorruptLocalIdentity),
    }
}

/// Install a transferred root key and registry onto an existing non-root mesh member.
pub fn install_transferred_root(
    dir: &Path,
    root_pkcs8: &[u8],
    registry_json: &[u8],
    now_ms: u64,
    validity_ms: u64,
) -> Result<RootAuthority, IdentityError> {
    let root = Ed25519KeyPair::from_pkcs8(root_pkcs8).map_err(|_| IdentityError::Malformed)?;
    let spki = spki_from_raw(root.public_key().as_ref());
    let registry: Registry =
        serde_json::from_slice(registry_json).map_err(|_| IdentityError::Malformed)?;
    validate_registry(&registry, &spki)?;
    let _lock = RegistryLock::acquire(dir)?;
    let loaded = match load_mesh(dir) {
        MeshIdentity::Absent => return Err(IdentityError::NotInitialized),
        MeshIdentity::Corrupt(_) => return Err(IdentityError::CorruptLocalIdentity),
        MeshIdentity::Ready(loaded) => loaded,
    };
    if loaded.root_spki != spki {
        return Err(IdentityError::WrongMesh);
    }
    if loaded.root.is_some() {
        return Err(IdentityError::AlreadyInitialized);
    }
    let root_path = dir.join(ROOT_KEY_FILE);
    let registry_path = dir.join(REGISTRY_FILE);
    let membership_path = dir.join(MEMBERSHIP_FILE);
    match std::fs::symlink_metadata(&root_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(IdentityError::Io),
        Ok(_) => return Err(IdentityError::CorruptLocalIdentity),
    }
    let mut authority = RootAuthority {
        dir: dir.to_path_buf(),
        pkcs8: root_pkcs8.to_vec(),
        spki,
        registry,
    };
    let credential = authority.register_restored_device(
        loaded.device.spki(),
        &loaded.name,
        now_ms,
        validity_ms,
    )?;
    let registry_bytes =
        serde_json::to_vec(&authority.registry).map_err(|_| IdentityError::Malformed)?;
    // Publish the root marker last. If any write fails, keep the
    // previous non-root identity and remove any partial root state.
    let result = (|| {
        private_write(&registry_path, &registry_bytes)?;
        private_write(&membership_path, credential.as_bytes())?;
        private_write(&root_path, &authority.pkcs8)
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&root_path);
        let _ = std::fs::remove_file(&registry_path);
        let _ = private_write(&membership_path, loaded.presentation.as_bytes());
        return Err(error);
    }
    Ok(authority)
}

/// Demote the local root to a regular mesh member, preserving device key and trust.
pub fn demote_root(dir: &Path, now_ms: u64, validity_ms: u64) -> Result<(), IdentityError> {
    let guard = begin_root_transfer(dir)?;
    demote_root_with_guard(dir, &guard, now_ms, validity_ms)
}

pub(super) fn demote_root_with_guard(
    dir: &Path,
    _guard: &RootTransferGuard,
    now_ms: u64,
    validity_ms: u64,
) -> Result<(), IdentityError> {
    let _lock = RegistryLock::acquire(dir)?;
    let loaded = match load_mesh(dir) {
        MeshIdentity::Absent => return Err(IdentityError::NotInitialized),
        MeshIdentity::Corrupt(_) => return Err(IdentityError::CorruptLocalIdentity),
        MeshIdentity::Ready(loaded) => loaded,
    };
    let mut authority = loaded.root.ok_or(IdentityError::NotRoot)?;
    let credential =
        authority.issue_member(loaded.device.spki(), &loaded.name, now_ms, validity_ms)?;
    private_write(&dir.join(MEMBERSHIP_FILE), credential.as_bytes())?;
    let trust = StoredTrust {
        version: 1,
        root_spki: hex_encode(&loaded.root_spki),
        peers: Vec::new(),
    };
    let trust_bytes = serde_json::to_vec(&trust).map_err(|_| IdentityError::Malformed)?;
    // Write mesh-trust.json before removing root files so load_mesh can always verify root_spki.
    private_write(&dir.join(TRUST_FILE), &trust_bytes)?;
    for file in [ROOT_KEY_FILE, REGISTRY_FILE, ISSUED_FILE] {
        match std::fs::remove_file(dir.join(file)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(IdentityError::Io),
        }
    }
    Ok(())
}

pub fn verify(
    trusted_root_spki: &[u8],
    presented: Option<&[u8]>,
    tls_spki: &[u8],
    now_ms: u64,
) -> Result<VerifiedMember, VerifyError> {
    let bytes = presented.ok_or(VerifyError::Malformed)?;
    match bytes.first().copied() {
        Some(MEMBER_BUNDLE_KIND) => {
            let (claimed_mesh, statement) = parse_member_bundle(bytes)?;
            let trusted_mesh = mesh_id(trusted_root_spki);
            if claimed_mesh != trusted_mesh {
                return Err(VerifyError::WrongMesh);
            }
            verify_statement(trusted_root_spki, MEMBER_DOMAIN, &statement)?;
            let payload = parse_member(&statement.payload)?;
            if payload.mesh_id != trusted_mesh {
                return Err(VerifyError::WrongMesh);
            }
            verify_times(payload.not_before, payload.not_after, now_ms)?;
            if payload.device_spki != tls_spki {
                return Err(VerifyError::KeyMismatch);
            }
            Ok(VerifiedMember {
                spki: payload.device_spki,
                name: payload.device_name,
                not_after: payload.not_after,
                kind: CredentialKind::Member,
                invite_id: None,
                invite_not_after: None,
                invite_delegate_spki: None,
            })
        }
        Some(FIRST_BUNDLE_KIND) => verify_first(trusted_root_spki, bytes, tls_spki, now_ms),
        _ => Err(VerifyError::Malformed),
    }
}

/// Which device holds the root key, as the root states it. It is there to be
/// shown: nothing is allowed or refused because of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootDevice {
    /// The fingerprint of the device.
    pub device_fp: String,
    pub issued_at: u64,
    pub not_after: u64,
}

impl RootDevice {
    pub(crate) fn renewal_due(&self, now_ms: u64) -> bool {
        now_ms > renewal_half_life(self.issued_at, self.not_after)
    }
}

/// Read a statement of [`RootAuthority::sign_root_device`].
pub fn verify_root_device(
    trusted_root_spki: &[u8],
    bytes: &[u8],
    now_ms: u64,
) -> Result<RootDevice, VerifyError> {
    let statement = parse_statement(bytes)?;
    verify_statement(trusted_root_spki, ROOT_DEVICE_DOMAIN, &statement)?;
    let mut input = statement.payload.as_slice();
    if take_u8(&mut input)? != ROOT_DEVICE_PAYLOAD_VERSION {
        return Err(VerifyError::Malformed);
    }
    if take_exact(&mut input, 32)? != mesh_id(trusted_root_spki) {
        return Err(VerifyError::WrongMesh);
    }
    let device_fp = hex_encode(take_exact(&mut input, 32)?);
    let issued_at = take_u64(&mut input)?;
    let not_after = take_u64(&mut input)?;
    if !input.is_empty() || issued_at >= not_after {
        return Err(VerifyError::Malformed);
    }
    verify_times(issued_at, not_after, now_ms)?;
    Ok(RootDevice {
        device_fp,
        issued_at,
        not_after,
    })
}

/// Returns true when the presented bytes carry a Member credential bundle marker.
pub fn is_member_bundle(presented: &[u8]) -> bool {
    presented.first().copied() == Some(MEMBER_BUNDLE_KIND)
}

/// Member presentation with signature, mesh, and TLS binding checked, times not.
/// First bundles and other kinds are [`VerifyError::Expired`] so the caller can refuse them.
pub fn verify_member_ignore_expiry(
    trusted_root_spki: &[u8],
    presented: &[u8],
    tls_spki: &[u8],
) -> Result<VerifiedMember, VerifyError> {
    if presented.first().copied() != Some(MEMBER_BUNDLE_KIND) {
        return Err(VerifyError::Expired);
    }
    let (claimed_mesh, statement) = parse_member_bundle(presented)?;
    let trusted_mesh = mesh_id(trusted_root_spki);
    if claimed_mesh != trusted_mesh {
        return Err(VerifyError::WrongMesh);
    }
    verify_statement(trusted_root_spki, MEMBER_DOMAIN, &statement)?;
    let payload = parse_member(&statement.payload)?;
    if payload.mesh_id != trusted_mesh {
        return Err(VerifyError::WrongMesh);
    }
    if !tls_spki.is_empty() && payload.device_spki != tls_spki {
        return Err(VerifyError::KeyMismatch);
    }
    Ok(VerifiedMember {
        spki: payload.device_spki,
        name: payload.device_name,
        not_after: payload.not_after,
        kind: CredentialKind::Member,
        invite_id: None,
        invite_not_after: None,
        invite_delegate_spki: None,
    })
}

pub(crate) fn verify_device_signature(
    device_spki: &[u8],
    message: &[u8],
    signature: &[u8],
) -> Result<(), VerifyError> {
    let raw = raw_from_spki(device_spki).ok_or(VerifyError::Malformed)?;
    UnparsedPublicKey::new(&ED25519, raw)
        .verify(message, signature)
        .map_err(|_| VerifyError::BadSignature)
}

pub(crate) struct VerifiedCredentialValidity {
    member: VerifiedMember,
    not_before: u64,
}

impl VerifiedCredentialValidity {
    pub(crate) fn spki(&self) -> &[u8] {
        &self.member.spki
    }

    pub(crate) fn member(&self) -> &VerifiedMember {
        &self.member
    }

    pub(crate) fn not_before(&self) -> u64 {
        self.not_before
    }

    pub(crate) fn not_after(&self) -> u64 {
        self.member.not_after
    }
}

/// Verify any supported mesh presentation without a TLS channel binding.
/// The embedded SPKI is used only to call the normal verifier, which then
/// checks the complete root/delegation signature and validity chain.
pub(crate) fn verify_anywhere(
    trusted_root_spki: &[u8],
    presented: &[u8],
    now_ms: u64,
) -> Result<VerifiedMember, VerifyError> {
    let device_spki = match presented.first().copied() {
        Some(MEMBER_BUNDLE_KIND) => {
            let (_, statement) = parse_member_bundle(presented)?;
            parse_member(&statement.payload)?.device_spki
        }
        Some(FIRST_BUNDLE_KIND) => {
            let (_, _, statement) = parse_first_bundle(presented)?;
            parse_first(&statement.payload)?.device_spki
        }
        _ => return Err(VerifyError::Malformed),
    };
    verify(trusted_root_spki, Some(presented), &device_spki, now_ms)
}

pub(crate) fn verify_anywhere_with_validity(
    trusted_root_spki: &[u8],
    presented: &[u8],
    now_ms: u64,
) -> Result<VerifiedCredentialValidity, VerifyError> {
    let not_before = match presented.first().copied() {
        Some(MEMBER_BUNDLE_KIND) => {
            let (_, statement) = parse_member_bundle(presented)?;
            parse_member(&statement.payload)?.not_before
        }
        Some(FIRST_BUNDLE_KIND) => {
            let (_, _, statement) = parse_first_bundle(presented)?;
            parse_first(&statement.payload)?.not_before
        }
        _ => return Err(VerifyError::Malformed),
    };
    let member = verify_anywhere(trusted_root_spki, presented, now_ms)?;
    Ok(VerifiedCredentialValidity { member, not_before })
}

/// Verify a member presentation without a TLS SPKI (bundle forwarding).
pub fn verify_member_anywhere(
    trusted_root_spki: &[u8],
    presented: &[u8],
    now_ms: u64,
) -> Result<VerifiedMember, VerifyError> {
    let unbound = verify_member_ignore_expiry(trusted_root_spki, presented, &[])?;
    verify(trusted_root_spki, Some(presented), &unbound.spki, now_ms)
}

pub fn renewal_due(presented: &[u8], now_ms: u64) -> Result<bool, VerifyError> {
    let (not_before, not_after) = match presented.first().copied() {
        Some(MEMBER_BUNDLE_KIND) => {
            let (_, statement) = parse_member_bundle(presented)?;
            let payload = parse_member(&statement.payload)?;
            (payload.not_before, payload.not_after)
        }
        Some(FIRST_BUNDLE_KIND) => {
            let (_, _, statement) = parse_first_bundle(presented)?;
            let payload = parse_first(&statement.payload)?;
            (payload.not_before, payload.not_after)
        }
        _ => return Err(VerifyError::Malformed),
    };
    Ok(now_ms > renewal_half_life(not_before, not_after))
}

fn renewal_half_life(not_before: u64, not_after: u64) -> u64 {
    not_before + (not_after - not_before) / 2
}

/// When this credential should be renewed (half-life).
pub fn renewal_due_at(presented: &[u8]) -> Result<u64, VerifyError> {
    let (not_before, not_after) = match presented.first().copied() {
        Some(MEMBER_BUNDLE_KIND) => {
            let (_, statement) = parse_member_bundle(presented)?;
            let payload = parse_member(&statement.payload)?;
            (payload.not_before, payload.not_after)
        }
        Some(FIRST_BUNDLE_KIND) => {
            let (_, _, statement) = parse_first_bundle(presented)?;
            let payload = parse_first(&statement.payload)?;
            (payload.not_before, payload.not_after)
        }
        _ => return Err(VerifyError::Malformed),
    };
    Ok(renewal_half_life(not_before, not_after))
}

fn verify_first(
    trusted_root_spki: &[u8],
    bytes: &[u8],
    tls_spki: &[u8],
    now_ms: u64,
) -> Result<VerifiedMember, VerifyError> {
    let (claimed_mesh, delegation_statement, first_statement) = parse_first_bundle(bytes)?;
    let trusted_mesh = mesh_id(trusted_root_spki);
    if claimed_mesh != trusted_mesh {
        return Err(VerifyError::WrongMesh);
    }
    let delegation = verify_delegation(trusted_root_spki, &delegation_statement, now_ms)?;
    verify_statement(&delegation.delegate_spki, FIRST_DOMAIN, &first_statement)?;
    let first = parse_first(&first_statement.payload)?;
    if first.mesh_id != trusted_mesh {
        return Err(VerifyError::WrongMesh);
    }
    if first.invite_id != delegation.invite_id || first.not_after > delegation.not_after {
        return Err(VerifyError::DelegationMisuse);
    }
    verify_times(first.not_before, first.not_after, now_ms)?;
    if first.device_spki != tls_spki {
        return Err(VerifyError::KeyMismatch);
    }
    Ok(VerifiedMember {
        spki: first.device_spki,
        name: first.device_name,
        not_after: first.not_after,
        kind: CredentialKind::First,
        invite_id: Some(first.invite_id),
        invite_not_after: Some(delegation.not_after),
        invite_delegate_spki: Some(delegation.delegate_spki),
    })
}

fn verify_delegation(
    trusted_root_spki: &[u8],
    statement: &SignedStatement,
    now_ms: u64,
) -> Result<DelegationPayload, VerifyError> {
    verify_statement(trusted_root_spki, DELEGATION_DOMAIN, statement)?;
    let delegation = parse_delegation(&statement.payload)?;
    if delegation.mesh_id != mesh_id(trusted_root_spki) {
        return Err(VerifyError::WrongMesh);
    }
    if now_ms >= delegation.not_after.saturating_add(SKEW_MS) {
        return Err(VerifyError::DelegationExpired);
    }
    Ok(delegation)
}

fn verify_times(not_before: u64, not_after: u64, now_ms: u64) -> Result<(), VerifyError> {
    if now_ms < not_before.saturating_sub(SKEW_MS) {
        return Err(VerifyError::NotYetValid);
    }
    if now_ms >= not_after.saturating_add(SKEW_MS) {
        return Err(VerifyError::Expired);
    }
    Ok(())
}

fn sign_statement(
    key: &Ed25519KeyPair,
    domain: &[u8],
    payload: Vec<u8>,
) -> Result<SignedStatement, IdentityError> {
    let message = signed_message(domain, &payload);
    Ok(SignedStatement {
        signature: key.sign(&message).as_ref().to_vec(),
        payload,
    })
}

fn verify_statement(
    spki: &[u8],
    domain: &[u8],
    statement: &SignedStatement,
) -> Result<(), VerifyError> {
    let raw = raw_from_spki(spki).ok_or(VerifyError::Malformed)?;
    UnparsedPublicKey::new(&ED25519, raw)
        .verify(
            &signed_message(domain, &statement.payload),
            &statement.signature,
        )
        .map_err(|_| VerifyError::BadSignature)
}

fn signed_message(domain: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(domain.len() + 1 + payload.len());
    message.extend_from_slice(domain);
    message.push(0);
    message.extend_from_slice(payload);
    message
}

fn encode_member(payload: &MemberPayload) -> Result<Vec<u8>, IdentityError> {
    let mut out = Vec::new();
    out.push(MEMBER_PAYLOAD_VERSION);
    out.extend_from_slice(&payload.mesh_id);
    put_bytes(&mut out, &payload.device_spki)?;
    put_bytes(&mut out, payload.device_name.as_bytes())?;
    out.extend_from_slice(&payload.not_before.to_be_bytes());
    out.extend_from_slice(&payload.not_after.to_be_bytes());
    out.extend_from_slice(&payload.serial.to_be_bytes());
    Ok(out)
}

fn parse_member(bytes: &[u8]) -> Result<MemberPayload, VerifyError> {
    let mut input = bytes;
    if take_u8(&mut input)? != MEMBER_PAYLOAD_VERSION {
        return Err(VerifyError::Malformed);
    }
    let mesh_id: [u8; 32] = take_exact(&mut input, 32)?
        .try_into()
        .map_err(|_| VerifyError::Malformed)?;
    let device_spki = take_bytes(&mut input)?.to_vec();
    raw_from_spki(&device_spki).ok_or(VerifyError::Malformed)?;
    let device_name = std::str::from_utf8(take_bytes(&mut input)?)
        .map_err(|_| VerifyError::Malformed)?
        .to_string();
    let not_before = take_u64(&mut input)?;
    let not_after = take_u64(&mut input)?;
    let serial = take_u64(&mut input)?;
    if !input.is_empty() || not_before >= not_after || device_name.is_empty() {
        return Err(VerifyError::Malformed);
    }
    Ok(MemberPayload {
        mesh_id,
        device_spki,
        device_name,
        not_before,
        not_after,
        serial,
    })
}

fn encode_delegation(payload: &DelegationPayload) -> Result<Vec<u8>, IdentityError> {
    let mut out = Vec::new();
    out.push(DELEGATION_PAYLOAD_VERSION);
    out.extend_from_slice(&payload.mesh_id);
    put_bytes(&mut out, &payload.delegate_spki)?;
    out.extend_from_slice(&payload.invite_id);
    out.extend_from_slice(&payload.not_after.to_be_bytes());
    Ok(out)
}

fn parse_delegation(bytes: &[u8]) -> Result<DelegationPayload, VerifyError> {
    let mut input = bytes;
    if take_u8(&mut input)? != DELEGATION_PAYLOAD_VERSION {
        return Err(VerifyError::Malformed);
    }
    let mesh_id = take_exact(&mut input, 32)?
        .try_into()
        .map_err(|_| VerifyError::Malformed)?;
    let delegate_spki = take_bytes(&mut input)?.to_vec();
    raw_from_spki(&delegate_spki).ok_or(VerifyError::Malformed)?;
    let invite_id = take_exact(&mut input, 16)?
        .try_into()
        .map_err(|_| VerifyError::Malformed)?;
    let not_after = take_u64(&mut input)?;
    if !input.is_empty() {
        return Err(VerifyError::Malformed);
    }
    Ok(DelegationPayload {
        mesh_id,
        delegate_spki,
        invite_id,
        not_after,
    })
}

fn encode_first(payload: &FirstPayload) -> Result<Vec<u8>, IdentityError> {
    let mut out = Vec::new();
    out.push(FIRST_PAYLOAD_VERSION);
    out.extend_from_slice(&payload.mesh_id);
    put_bytes(&mut out, &payload.device_spki)?;
    put_bytes(&mut out, payload.device_name.as_bytes())?;
    out.extend_from_slice(&payload.not_before.to_be_bytes());
    out.extend_from_slice(&payload.not_after.to_be_bytes());
    out.extend_from_slice(&payload.invite_id);
    Ok(out)
}

fn parse_first(bytes: &[u8]) -> Result<FirstPayload, VerifyError> {
    let mut input = bytes;
    if take_u8(&mut input)? != FIRST_PAYLOAD_VERSION {
        return Err(VerifyError::Malformed);
    }
    let mesh_id = take_exact(&mut input, 32)?
        .try_into()
        .map_err(|_| VerifyError::Malformed)?;
    let device_spki = take_bytes(&mut input)?.to_vec();
    raw_from_spki(&device_spki).ok_or(VerifyError::Malformed)?;
    let device_name = std::str::from_utf8(take_bytes(&mut input)?)
        .map_err(|_| VerifyError::Malformed)?
        .to_string();
    let not_before = take_u64(&mut input)?;
    let not_after = take_u64(&mut input)?;
    let invite_id = take_exact(&mut input, 16)?
        .try_into()
        .map_err(|_| VerifyError::Malformed)?;
    if !input.is_empty() || not_before >= not_after || device_name.is_empty() {
        return Err(VerifyError::Malformed);
    }
    Ok(FirstPayload {
        mesh_id,
        device_spki,
        device_name,
        not_before,
        not_after,
        invite_id,
    })
}

fn encode_member_bundle(mesh_id: &[u8; 32], statement: &SignedStatement) -> Vec<u8> {
    let encoded = encode_statement(statement);
    let mut out = vec![MEMBER_BUNDLE_KIND];
    out.extend_from_slice(mesh_id);
    out.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
    out.extend_from_slice(&encoded);
    out
}

fn parse_member_bundle(bytes: &[u8]) -> Result<([u8; 32], SignedStatement), VerifyError> {
    let mut input = bytes;
    if take_u8(&mut input)? != MEMBER_BUNDLE_KIND {
        return Err(VerifyError::Malformed);
    }
    let claimed_mesh = take_exact(&mut input, 32)?
        .try_into()
        .map_err(|_| VerifyError::Malformed)?;
    let len = take_u32(&mut input)? as usize;
    let encoded = take_exact(&mut input, len)?;
    if !input.is_empty() {
        return Err(VerifyError::Malformed);
    }
    Ok((claimed_mesh, parse_statement(encoded)?))
}

fn encode_first_bundle(
    mesh_id: &[u8; 32],
    delegation: &SignedStatement,
    first: &SignedStatement,
) -> Vec<u8> {
    let delegation = encode_statement(delegation);
    let first = encode_statement(first);
    let mut out = vec![FIRST_BUNDLE_KIND];
    out.extend_from_slice(mesh_id);
    out.extend_from_slice(&(delegation.len() as u32).to_be_bytes());
    out.extend_from_slice(&delegation);
    out.extend_from_slice(&(first.len() as u32).to_be_bytes());
    out.extend_from_slice(&first);
    out
}

fn parse_first_bundle(
    bytes: &[u8],
) -> Result<([u8; 32], SignedStatement, SignedStatement), VerifyError> {
    let mut input = bytes;
    if take_u8(&mut input)? != FIRST_BUNDLE_KIND {
        return Err(VerifyError::Malformed);
    }
    let claimed_mesh = take_exact(&mut input, 32)?
        .try_into()
        .map_err(|_| VerifyError::Malformed)?;
    let delegation_len = take_u32(&mut input)? as usize;
    let delegation = parse_statement(take_exact(&mut input, delegation_len)?)?;
    let first_len = take_u32(&mut input)? as usize;
    let first = parse_statement(take_exact(&mut input, first_len)?)?;
    if !input.is_empty() {
        return Err(VerifyError::Malformed);
    }
    Ok((claimed_mesh, delegation, first))
}

fn encode_invite(invite: &InviteData) -> Result<Vec<u8>, IdentityError> {
    let delegation = encode_statement(&invite.delegation);
    let mut out = Vec::new();
    out.extend_from_slice(INVITE_MAGIC);
    put_bytes(&mut out, &invite.root_spki)?;
    out.extend_from_slice(&(delegation.len() as u32).to_be_bytes());
    out.extend_from_slice(&delegation);
    put_bytes(&mut out, &invite.delegate_pkcs8)?;
    out.extend_from_slice(&(invite.peers.len() as u16).to_be_bytes());
    for peer in &invite.peers {
        put_bytes(&mut out, peer.as_bytes())?;
    }
    Ok(out)
}

fn parse_invite(token: &str) -> Result<InviteData, IdentityError> {
    let encoded = token
        .strip_prefix(INVITE_PREFIX)
        .ok_or(IdentityError::Malformed)?;
    let bytes = hex_decode(encoded).ok_or(IdentityError::Malformed)?;
    let mut input = bytes.as_slice();
    if take_exact(&mut input, INVITE_MAGIC.len()).map_err(|_| IdentityError::Malformed)?
        != INVITE_MAGIC
    {
        return Err(IdentityError::Malformed);
    }
    let root_spki = take_bytes(&mut input)
        .map_err(|_| IdentityError::Malformed)?
        .to_vec();
    raw_from_spki(&root_spki).ok_or(IdentityError::Malformed)?;
    let delegation_len = take_u32(&mut input).map_err(|_| IdentityError::Malformed)? as usize;
    let delegation = parse_statement(
        take_exact(&mut input, delegation_len).map_err(|_| IdentityError::Malformed)?,
    )
    .map_err(|_| IdentityError::Malformed)?;
    let delegate_pkcs8 = take_bytes(&mut input)
        .map_err(|_| IdentityError::Malformed)?
        .to_vec();
    let peer_count = u16::from_be_bytes(
        take_exact(&mut input, 2)
            .map_err(|_| IdentityError::Malformed)?
            .try_into()
            .map_err(|_| IdentityError::Malformed)?,
    ) as usize;
    let mut peers = Vec::with_capacity(peer_count);
    for _ in 0..peer_count {
        peers.push(
            std::str::from_utf8(take_bytes(&mut input).map_err(|_| IdentityError::Malformed)?)
                .map_err(|_| IdentityError::Malformed)?
                .to_string(),
        );
    }
    if !input.is_empty() {
        return Err(IdentityError::Malformed);
    }
    Ok(InviteData {
        root_spki,
        delegation,
        delegate_pkcs8,
        peers,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvitePeerHint {
    pub address: String,
    pub key: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InviteHints {
    pub peers: Vec<InvitePeerHint>,
    pub relay: Option<(String, String)>,
    pub relay_transport: Option<String>,
    pub relay_ohttp_relay: Option<String>,
    pub relay_ohttp_gateway: Option<String>,
    pub relay_ohttp_streaming: Option<String>,
}

pub fn encode_invite_peer(addr: &str, fp: &str, name: &str) -> String {
    format!("peer:{addr}#{fp}@{name}")
}

pub fn encode_invite_relay(url: &str, pin: &str) -> String {
    encode_invite_relay_transport(url, pin, "rpk")
}

pub fn encode_invite_relay_transport(url: &str, pin: &str, transport: &str) -> String {
    encode_invite_relay_full(url, pin, transport, None, None, None)
}

pub fn encode_invite_relay_full(
    url: &str,
    pin: &str,
    transport: &str,
    ohttp_relay: Option<&str>,
    ohttp_gateway: Option<&str>,
    ohttp_streaming: Option<&str>,
) -> String {
    if transport == "rpk" {
        return format!("relay:{url}#{pin}");
    }
    let mut s = format!("relay:{url}#{pin}|{transport}");
    if transport == "ohttp" {
        if let Some(r) = ohttp_relay {
            s.push('|');
            s.push_str(r);
            // `auto` is the joiner's default; older joiners ignore the field.
            let streaming = ohttp_streaming.filter(|mode| *mode != "auto");
            if ohttp_gateway.is_some() || streaming.is_some() {
                s.push('|');
                s.push_str(ohttp_gateway.unwrap_or(""));
            }
            if let Some(mode) = streaming {
                s.push('|');
                s.push_str(mode);
            }
        }
    }
    s
}

pub fn parse_invite_hints(entries: &[String]) -> InviteHints {
    let mut hints = InviteHints::default();
    for raw in entries {
        if let Some(rest) = raw.strip_prefix("peer:") {
            let (addr, meta) = rest.split_once('#').unwrap_or((rest, ""));
            let (fp, name) = meta.split_once('@').unwrap_or((meta, ""));
            if !addr.is_empty() {
                hints.peers.push(InvitePeerHint {
                    address: addr.to_string(),
                    key: if is_fingerprint(fp) {
                        fp.to_ascii_lowercase()
                    } else {
                        String::new()
                    },
                    name: name.to_string(),
                });
            }
        } else if let Some(rest) = raw.strip_prefix("relay:") {
            if let Some((url, rest)) = rest.split_once('#') {
                let mut parts = rest.split('|');
                let pin = parts.next().unwrap_or("");
                let transport = parts.next();
                let ohttp_relay = parts.next().filter(|s| !s.is_empty());
                let ohttp_gateway = parts.next().filter(|s| !s.is_empty());
                let ohttp_streaming = parts
                    .next()
                    .filter(|mode| matches!(*mode, "auto" | "chunked" | "poll"));
                if !url.is_empty() && is_fingerprint(pin) {
                    hints.relay = Some((url.to_string(), pin.to_ascii_lowercase()));
                    hints.relay_transport = transport
                        .filter(|t| matches!(*t, "https" | "rpk" | "ohttp"))
                        .map(str::to_string);
                    if hints.relay_transport.as_deref() == Some("ohttp") {
                        hints.relay_ohttp_relay = ohttp_relay.map(str::to_string);
                        hints.relay_ohttp_gateway = ohttp_gateway.map(str::to_string);
                        hints.relay_ohttp_streaming = ohttp_streaming.map(str::to_string);
                    }
                }
            }
        } else if !raw.is_empty() {
            // Legacy plain address entry
            hints.peers.push(InvitePeerHint {
                address: raw.clone(),
                key: String::new(),
                name: String::new(),
            });
        }
    }
    hints
}

fn encode_statement(statement: &SignedStatement) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + statement.payload.len() + SIGNATURE_LEN);
    out.extend_from_slice(&(statement.payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&statement.payload);
    out.extend_from_slice(&statement.signature);
    out
}

fn parse_statement(bytes: &[u8]) -> Result<SignedStatement, VerifyError> {
    let mut input = bytes;
    let payload_len = take_u32(&mut input)? as usize;
    let payload = take_exact(&mut input, payload_len)?.to_vec();
    let signature = take_exact(&mut input, SIGNATURE_LEN)?.to_vec();
    if !input.is_empty() {
        return Err(VerifyError::Malformed);
    }
    Ok(SignedStatement { payload, signature })
}

fn spki_from_raw(raw: &[u8]) -> Vec<u8> {
    let mut spki = Vec::with_capacity(ED25519_SPKI_PREFIX.len() + raw.len());
    spki.extend_from_slice(ED25519_SPKI_PREFIX);
    spki.extend_from_slice(raw);
    spki
}

pub(crate) fn raw_from_spki(spki: &[u8]) -> Option<&[u8]> {
    spki.strip_prefix(ED25519_SPKI_PREFIX)
        .filter(|raw| raw.len() == 32)
}

pub const ROOT_PUBKEY_PREFIX: &str = "pi-mesh-root-pub-v1.";

pub fn encode_root_pubkey(spki: &[u8]) -> String {
    format!(
        "{ROOT_PUBKEY_PREFIX}{}",
        super::handshake::base64_encode(spki)
    )
}

pub fn parse_root_pubkey(spec: &str) -> Result<Vec<u8>, String> {
    let trimmed = spec.trim();
    if let Some(b64) = trimmed.strip_prefix(ROOT_PUBKEY_PREFIX) {
        let bytes = super::handshake::base64_decode(b64)
            .ok_or_else(|| "invalid root pubkey base64".to_string())?;
        if raw_from_spki(&bytes).is_none() {
            return Err("invalid Ed25519 SPKI in root pubkey".into());
        }
        return Ok(bytes);
    }
    if let Some(bytes) = hex_decode(trimmed) {
        if raw_from_spki(&bytes).is_some() {
            return Ok(bytes);
        }
    }
    Err("expected 'pi-mesh-root-pub-v1.<base64>' or 88-char hex Ed25519 SPKI".into())
}

pub(crate) fn mesh_id(root_spki: &[u8]) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, root_spki);
    digest.as_ref().try_into().expect("sha256 length")
}

/// Lowercase hex SHA-256 of a DER SubjectPublicKeyInfo. Used as the mesh id
/// (root SPKI) and as a device fingerprint.
pub fn fingerprint(spki: &[u8]) -> String {
    hex_encode(&mesh_id(spki))
}

pub fn is_fingerprint(text: &str) -> bool {
    text.len() == 64 && text.is_ascii() && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), IdentityError> {
    let len = u16::try_from(bytes.len()).map_err(|_| IdentityError::Malformed)?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn take_u8(input: &mut &[u8]) -> Result<u8, VerifyError> {
    Ok(take_exact(input, 1)?[0])
}

fn take_u32(input: &mut &[u8]) -> Result<u32, VerifyError> {
    Ok(u32::from_be_bytes(
        take_exact(input, 4)?
            .try_into()
            .map_err(|_| VerifyError::Malformed)?,
    ))
}

fn take_u64(input: &mut &[u8]) -> Result<u64, VerifyError> {
    Ok(u64::from_be_bytes(
        take_exact(input, 8)?
            .try_into()
            .map_err(|_| VerifyError::Malformed)?,
    ))
}

fn take_bytes<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], VerifyError> {
    let len = u16::from_be_bytes(
        take_exact(input, 2)?
            .try_into()
            .map_err(|_| VerifyError::Malformed)?,
    ) as usize;
    take_exact(input, len)
}

fn take_exact<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8], VerifyError> {
    if input.len() < len {
        return Err(VerifyError::Malformed);
    }
    let (head, tail) = input.split_at(len);
    *input = tail;
    Ok(head)
}

fn encrypt_root_backup(
    root_pkcs8: &[u8],
    registry: &[u8],
    passphrase: &str,
) -> Result<RootBackup, IdentityError> {
    let mut plaintext = Vec::new();
    plaintext.extend_from_slice(ROOT_PLAINTEXT_MAGIC);
    put_bytes(&mut plaintext, root_pkcs8)?;
    let registry_len = u32::try_from(registry.len()).map_err(|_| IdentityError::Malformed)?;
    plaintext.extend_from_slice(&registry_len.to_be_bytes());
    plaintext.extend_from_slice(registry);
    let mut salt = [0u8; BACKUP_SALT_LEN];
    let mut nonce_bytes = [0u8; BACKUP_NONCE_LEN];
    let random = SystemRandom::new();
    random.fill(&mut salt).map_err(|_| IdentityError::Crypto)?;
    random
        .fill(&mut nonce_bytes)
        .map_err(|_| IdentityError::Crypto)?;
    let key = backup_key(passphrase, &salt);
    let key = UnboundKey::new(&AES_256_GCM, &key).map_err(|_| IdentityError::Crypto)?;
    LessSafeKey::new(key)
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(ROOT_BACKUP_MAGIC.as_slice()),
            &mut plaintext,
        )
        .map_err(|_| IdentityError::Crypto)?;
    let mut blob = Vec::new();
    blob.extend_from_slice(ROOT_BACKUP_MAGIC);
    blob.extend_from_slice(&PBKDF2_ITERATIONS.to_be_bytes());
    blob.extend_from_slice(&salt);
    blob.extend_from_slice(&nonce_bytes);
    let ciphertext_len = u32::try_from(plaintext.len()).map_err(|_| IdentityError::Malformed)?;
    blob.extend_from_slice(&ciphertext_len.to_be_bytes());
    blob.extend_from_slice(&plaintext);
    Ok(RootBackup(format!(
        "{ROOT_BACKUP_PREFIX}{}",
        hex_encode(&blob)
    )))
}

fn validate_registry(registry: &Registry, root_spki: &[u8]) -> Result<(), IdentityError> {
    if registry.version != 1
        || registry.mesh_id != hex_encode(&mesh_id(root_spki))
        || registry.next_serial == 0
    {
        return Err(IdentityError::Malformed);
    }
    for member in &registry.members {
        if member.name.is_empty() || member.name.len() > u16::MAX as usize {
            return Err(IdentityError::Malformed);
        }
        let spki = hex_decode(&member.spki).ok_or(IdentityError::Malformed)?;
        raw_from_spki(&spki).ok_or(IdentityError::Malformed)?;
    }
    for revoked in &registry.revoked {
        let bytes = hex_decode(revoked).ok_or(IdentityError::Malformed)?;
        if bytes.len() != 32 && raw_from_spki(&bytes).is_none() {
            return Err(IdentityError::Malformed);
        }
    }
    for invite_id in &registry.used_invites {
        if hex_decode(invite_id)
            .filter(|bytes| bytes.len() == 16)
            .is_none()
        {
            return Err(IdentityError::Malformed);
        }
    }
    for issued in &registry.issued_invites {
        if hex_decode(&issued.id)
            .filter(|bytes| bytes.len() == 16)
            .is_none()
        {
            return Err(IdentityError::Malformed);
        }
    }
    for invite_id in &registry.revoked_invites {
        if hex_decode(invite_id)
            .filter(|bytes| bytes.len() == 16)
            .is_none()
        {
            return Err(IdentityError::Malformed);
        }
    }
    Ok(())
}

fn decrypt_root_backup(
    backup: &RootBackup,
    passphrase: &str,
) -> Result<(Vec<u8>, Registry), IdentityError> {
    let encoded = backup
        .expose_secret()
        .strip_prefix(ROOT_BACKUP_PREFIX)
        .ok_or(IdentityError::Malformed)?;
    let blob = hex_decode(encoded).ok_or(IdentityError::Malformed)?;
    let mut input = blob.as_slice();
    if take_exact(&mut input, ROOT_BACKUP_MAGIC.len()).map_err(|_| IdentityError::Malformed)?
        != ROOT_BACKUP_MAGIC
    {
        return Err(IdentityError::Malformed);
    }
    let iterations = take_u32(&mut input).map_err(|_| IdentityError::Malformed)?;
    if iterations != PBKDF2_ITERATIONS {
        return Err(IdentityError::Malformed);
    }
    let salt = take_exact(&mut input, BACKUP_SALT_LEN).map_err(|_| IdentityError::Malformed)?;
    let nonce: [u8; BACKUP_NONCE_LEN] = take_exact(&mut input, BACKUP_NONCE_LEN)
        .map_err(|_| IdentityError::Malformed)?
        .try_into()
        .map_err(|_| IdentityError::Malformed)?;
    let ciphertext_len = take_u32(&mut input).map_err(|_| IdentityError::Malformed)? as usize;
    let mut ciphertext = take_exact(&mut input, ciphertext_len)
        .map_err(|_| IdentityError::Malformed)?
        .to_vec();
    if !input.is_empty() {
        return Err(IdentityError::Malformed);
    }
    let key = backup_key(passphrase, salt);
    let key = UnboundKey::new(&AES_256_GCM, &key).map_err(|_| IdentityError::Crypto)?;
    let plaintext = LessSafeKey::new(key)
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(ROOT_BACKUP_MAGIC.as_slice()),
            &mut ciphertext,
        )
        .map_err(|_| IdentityError::InvalidPassphrase)?;
    let mut plaintext: &[u8] = plaintext;
    if take_exact(&mut plaintext, ROOT_PLAINTEXT_MAGIC.len())
        .map_err(|_| IdentityError::Malformed)?
        != ROOT_PLAINTEXT_MAGIC
    {
        return Err(IdentityError::Malformed);
    }
    let pkcs8 = take_bytes(&mut plaintext)
        .map_err(|_| IdentityError::Malformed)?
        .to_vec();
    let registry_len = take_u32(&mut plaintext).map_err(|_| IdentityError::Malformed)? as usize;
    let registry: Registry = serde_json::from_slice(
        take_exact(&mut plaintext, registry_len).map_err(|_| IdentityError::Malformed)?,
    )
    .map_err(|_| IdentityError::Malformed)?;
    if !plaintext.is_empty() {
        return Err(IdentityError::Malformed);
    }
    Ok((pkcs8, registry))
}

fn backup_key(passphrase: &str, salt: &[u8]) -> [u8; 32] {
    let mut key = [0u8; 32];
    pbkdf2::derive(
        PBKDF2_HMAC_SHA256,
        NonZeroU32::new(PBKDF2_ITERATIONS).expect("nonzero PBKDF2 iterations"),
        salt,
        passphrase.as_bytes(),
        &mut key,
    );
    key
}

fn private_dir(path: &Path) -> Result<(), IdentityError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|_| IdentityError::Io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| IdentityError::Io)?;
    }
    Ok(())
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum AtomicWriteFailure {
    BeforeRename,
    AfterRename,
}

#[cfg(test)]
thread_local! {
    static TEST_ATOMIC_WRITE_FAILURE: std::cell::RefCell<Option<(PathBuf, AtomicWriteFailure)>> = const { std::cell::RefCell::new(None) };
    static TEST_COMMIT_FAILURE_AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static TEST_LAST_CREATED_MODE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn atomic_write_fault(path: &Path, phase: AtomicWriteFailure) -> Result<(), IdentityError> {
    TEST_ATOMIC_WRITE_FAILURE.with_borrow_mut(|fault| {
        if fault
            .as_ref()
            .is_some_and(|(target, when)| target == path && *when == phase)
        {
            fault.take();
            return Err(IdentityError::Io);
        }
        Ok(())
    })
}

#[cfg(test)]
fn test_fail_commit_after_files(value: Option<usize>) {
    TEST_COMMIT_FAILURE_AFTER.with(|slot| slot.set(value));
}

#[cfg(test)]
fn test_reset_created_mode() {
    TEST_LAST_CREATED_MODE.with(|slot| slot.set(0));
}

#[cfg(test)]
fn test_last_created_mode() -> u32 {
    TEST_LAST_CREATED_MODE.with(std::cell::Cell::get)
}

#[cfg(test)]
fn test_commit_failure_after(file_count: usize) -> bool {
    TEST_COMMIT_FAILURE_AFTER.with(|slot| slot.get() == Some(file_count))
}

#[cfg(not(test))]
fn test_commit_failure_after(_file_count: usize) -> bool {
    false
}

fn write_new_synced_file(path: &Path, bytes: &[u8]) -> Result<(), IdentityError> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|_| IdentityError::Io)?;
    #[cfg(all(test, unix))]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = file.metadata().map_err(|_| IdentityError::Io)?.mode() & 0o777;
        TEST_LAST_CREATED_MODE.with(|slot| slot.set(mode));
    }
    file.write_all(bytes).map_err(|_| IdentityError::Io)?;
    file.sync_all().map_err(|_| IdentityError::Io)
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<(), IdentityError> {
    std::fs::File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| IdentityError::Io)
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<(), IdentityError> {
    Ok(())
}

fn commit_identity_files(dir: &Path, files: &[(&str, &[u8])]) -> Result<(), IdentityError> {
    let parent = dir.parent().ok_or(IdentityError::Io)?;
    std::fs::create_dir_all(parent).map_err(|_| IdentityError::Io)?;
    let _lock = RegistryLock::acquire(dir)?;
    let target_exists = dir.try_exists().map_err(|_| IdentityError::Io)?;
    if target_exists {
        private_dir(dir)?;
        if std::fs::read_dir(dir)
            .map_err(|_| IdentityError::Io)?
            .next()
            .is_some()
        {
            return Err(IdentityError::AlreadyInitialized);
        }
    }

    let id = uuid::Uuid::new_v4();
    let stage = parent.join(format!(".mesh-identity-{id}.stage"));
    let backup = parent.join(format!(".mesh-identity-{id}.empty"));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&stage).map_err(|_| IdentityError::Io)?;

    let stage_result = (|| {
        for (index, (name, bytes)) in files.iter().enumerate() {
            write_new_synced_file(&stage.join(name), bytes)?;
            if test_commit_failure_after(index + 1) {
                return Err(IdentityError::Io);
            }
        }
        sync_directory(&stage)
    })();
    if let Err(error) = stage_result {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(error);
    }

    if target_exists {
        std::fs::rename(dir, &backup).map_err(|_| IdentityError::Io)?;
        sync_directory(parent)?;
    }
    if std::fs::rename(&stage, dir).is_err() {
        let occupied = dir.try_exists().ok() == Some(true)
            && std::fs::read_dir(dir)
                .ok()
                .and_then(|mut entries| entries.next())
                .is_some();
        if target_exists {
            let _ = std::fs::rename(&backup, dir);
            let _ = sync_directory(parent);
        }
        let _ = std::fs::remove_dir_all(&stage);
        return Err(if occupied {
            IdentityError::AlreadyInitialized
        } else {
            IdentityError::Io
        });
    }
    sync_directory(parent)?;
    if target_exists {
        std::fs::remove_dir(&backup).map_err(|_| IdentityError::Io)?;
        sync_directory(parent)?;
    }
    Ok(())
}

/// Atomically write inside an existing identity directory while holding its registry lock.
pub(crate) fn private_write(path: &Path, bytes: &[u8]) -> Result<(), IdentityError> {
    #[cfg(unix)]
    let dir = path.parent().ok_or(IdentityError::Io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| IdentityError::Io)?;
    }
    write_private_file(path, bytes)
}

/// Atomically writes an owner-only file without touching the permissions of a
/// directory that may be shared with other services.
pub(crate) fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), IdentityError> {
    let dir = match path.parent().ok_or(IdentityError::Io)? {
        dir if dir.as_os_str().is_empty() => Path::new("."),
        dir => dir,
    };
    let tmp = dir.join(format!(".mesh-{}.tmp", uuid::Uuid::new_v4()));
    if let Err(error) = write_new_synced_file(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    let publish = || {
        #[cfg(test)]
        atomic_write_fault(path, AtomicWriteFailure::BeforeRename)?;
        std::fs::rename(&tmp, path).map_err(|_| IdentityError::Io)
    };
    if let Err(error) = publish() {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    #[cfg(test)]
    atomic_write_fault(path, AtomicWriteFailure::AfterRename)?;
    sync_directory(dir)
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let high = hex_nibble(pair[0])?;
            let low = hex_nibble(pair[1])?;
            Some((high << 4) | low)
        })
        .collect()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn lock_files_live_outside_the_renamed_identity_dir() {
        // Windows cannot rename a directory holding a file with an open
        // handle, so no lock handle may point inside the identity dir.
        let parent =
            std::env::temp_dir().join(format!("pi-famulus-lockpath-{}", uuid::Uuid::new_v4()));
        let dir = parent.join("mesh");
        for kind in [REGISTRY_LOCK_KIND, "first-seen"] {
            let path = sibling_lock_path(&dir, kind).unwrap();
            assert!(
                !path.starts_with(&dir),
                "{} is inside {}",
                path.display(),
                dir.display()
            );
            assert_eq!(path.parent(), Some(parent.as_path()));
        }
        assert_ne!(
            sibling_lock_path(&dir, REGISTRY_LOCK_KIND).unwrap(),
            sibling_lock_path(&dir, "first-seen").unwrap()
        );
        std::fs::create_dir(&parent).unwrap();
        let lock = RegistryLock::acquire(&dir).unwrap();
        assert!(sibling_lock_path(&dir, REGISTRY_LOCK_KIND)
            .unwrap()
            .is_file());
        assert!(
            !dir.exists(),
            "taking a registry lock created the mesh directory"
        );
        drop(lock);
        std::fs::remove_dir_all(&parent).unwrap();
    }

    use super::*;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("pi-famulus-mesh-{label}-{}", uuid::Uuid::new_v4()))
    }

    struct BackupParts {
        salt: Vec<u8>,
        nonce: Vec<u8>,
        ciphertext: Vec<u8>,
    }

    fn parse_backup_parts(text: &str) -> Result<BackupParts, IdentityError> {
        let encoded = text
            .strip_prefix(ROOT_BACKUP_PREFIX)
            .ok_or(IdentityError::Malformed)?;
        let bytes = hex_decode(encoded).ok_or(IdentityError::Malformed)?;
        let mut input = bytes.as_slice();
        if take_exact(&mut input, 4).map_err(|_| IdentityError::Malformed)? != ROOT_BACKUP_MAGIC {
            return Err(IdentityError::Malformed);
        }
        let _iterations = take_u32(&mut input).map_err(|_| IdentityError::Malformed)?;
        let salt = take_exact(&mut input, 16)
            .map_err(|_| IdentityError::Malformed)?
            .to_vec();
        let nonce = take_exact(&mut input, 12)
            .map_err(|_| IdentityError::Malformed)?
            .to_vec();
        let ciphertext_len = take_u32(&mut input).map_err(|_| IdentityError::Malformed)? as usize;
        let ciphertext = take_exact(&mut input, ciphertext_len)
            .map_err(|_| IdentityError::Malformed)?
            .to_vec();
        if !input.is_empty() {
            return Err(IdentityError::Malformed);
        }
        Ok(BackupParts {
            salt,
            nonce,
            ciphertext,
        })
    }

    #[test]
    fn device_signatures_and_forwarded_credentials_reuse_mesh_identity() {
        let now = 1_000_000;
        let root_dir = temp_dir("forwarded-credential");
        let initialized = RootAuthority::init(&root_dir, "founder", now, 7_000).unwrap();

        let verified = verify_anywhere(
            initialized.authority.root_spki(),
            initialized.credential.as_bytes(),
            now,
        )
        .unwrap();
        assert_eq!(verified.spki, initialized.device.spki());
        let validity = verify_anywhere_with_validity(
            initialized.authority.root_spki(),
            initialized.credential.as_bytes(),
            now,
        )
        .unwrap();
        assert_eq!(validity.not_before(), now);
        assert_eq!(validity.not_after(), now + 7_000);

        let message = b"pi-famulus identity signing seam";
        let signature = initialized.device.sign(message).unwrap();
        verify_device_signature(initialized.device.spki(), message, &signature).unwrap();

        let mut tampered = signature;
        tampered[0] ^= 1;
        assert_eq!(
            verify_device_signature(initialized.device.spki(), message, &tampered),
            Err(VerifyError::BadSignature)
        );

        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[test]
    fn credentials_verify_and_invalid_presentations_have_typed_reasons() {
        let now = 1_000_000;
        let root_dir = temp_dir("root");
        let initialized = RootAuthority::init(&root_dir, "founder", now, 7_000).unwrap();
        let verified = verify(
            initialized.authority.root_spki(),
            Some(initialized.credential.as_bytes()),
            initialized.device.spki(),
            now,
        )
        .unwrap();
        assert_eq!(verified.name, "founder");
        assert_eq!(verified.kind, CredentialKind::Member);

        let other_dir = temp_dir("other");
        let other = RootAuthority::init(&other_dir, "other", now, 7_000).unwrap();
        assert_eq!(
            verify(
                initialized.authority.root_spki(),
                Some(other.credential.as_bytes()),
                other.device.spki(),
                now,
            ),
            Err(VerifyError::WrongMesh)
        );
        assert_eq!(
            verify(
                initialized.authority.root_spki(),
                Some(initialized.credential.as_bytes()),
                initialized.device.spki(),
                now + 7_000 + SKEW_MS,
            ),
            Err(VerifyError::Expired)
        );
        assert_eq!(
            verify(
                initialized.authority.root_spki(),
                Some(initialized.credential.as_bytes()),
                initialized.device.spki(),
                now - SKEW_MS - 1,
            ),
            Err(VerifyError::NotYetValid)
        );
        assert_eq!(
            verify(
                initialized.authority.root_spki(),
                Some(initialized.credential.as_bytes()),
                other.device.spki(),
                now,
            ),
            Err(VerifyError::KeyMismatch)
        );
        assert_eq!(
            verify(
                initialized.authority.root_spki(),
                None,
                initialized.device.spki(),
                now,
            ),
            Err(VerifyError::Malformed)
        );
        assert_eq!(
            verify(
                initialized.authority.root_spki(),
                Some(b"not a credential"),
                initialized.device.spki(),
                now,
            ),
            Err(VerifyError::Malformed)
        );

        std::fs::remove_dir_all(root_dir).unwrap();
        std::fs::remove_dir_all(other_dir).unwrap();
    }

    #[test]
    fn tampered_statements_and_trailing_bytes_are_refused() {
        let now = 2_000_000;
        let dir = temp_dir("tamper");
        let initialized = RootAuthority::init(&dir, "founder", now, 10_000).unwrap();
        let original = initialized.credential.as_bytes();
        let (claimed_mesh, statement) = parse_member_bundle(original).unwrap();
        for index in 0..statement.payload.len() {
            let mut tampered = statement.clone();
            tampered.payload[index] ^= 1;
            let tampered = encode_member_bundle(&claimed_mesh, &tampered);
            assert_eq!(
                verify(
                    initialized.authority.root_spki(),
                    Some(&tampered),
                    initialized.device.spki(),
                    now,
                ),
                Err(VerifyError::BadSignature),
                "payload byte {index} was not authenticated"
            );
        }
        for index in 0..statement.signature.len() {
            let mut tampered = statement.clone();
            tampered.signature[index] ^= 1;
            let tampered = encode_member_bundle(&claimed_mesh, &tampered);
            assert_eq!(
                verify(
                    initialized.authority.root_spki(),
                    Some(&tampered),
                    initialized.device.spki(),
                    now,
                ),
                Err(VerifyError::BadSignature),
                "signature byte {index} was not authenticated"
            );
        }

        let mut trailing = original.to_vec();
        trailing.push(0);
        assert_eq!(
            verify(
                initialized.authority.root_spki(),
                Some(&trailing),
                initialized.device.spki(),
                now,
            ),
            Err(VerifyError::Malformed)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_self_consistent_foreign_root_is_not_a_trust_anchor() {
        let now = 3_000_000;
        let trusted_dir = temp_dir("trusted-root");
        let trusted = RootAuthority::init(&trusted_dir, "trusted", now, 10_000).unwrap();
        let attacker_dir = temp_dir("attacker-root");
        let mut attacker = RootAuthority::init(&attacker_dir, "attacker", now, 10_000).unwrap();
        let token = attacker
            .authority
            .create_invite(now, 20_000, vec!["127.0.0.1:7000".into()])
            .unwrap();
        let joiner_dir = temp_dir("foreign-joiner");
        let joined = join_local(&joiner_dir, token.expose_secret(), "joiner", now).unwrap();
        assert_eq!(
            verify(
                attacker.authority.root_spki(),
                Some(joined.credential.as_bytes()),
                joined.device.spki(),
                now,
            )
            .unwrap()
            .kind,
            CredentialKind::First
        );
        assert_eq!(
            verify(
                trusted.authority.root_spki(),
                Some(joined.credential.as_bytes()),
                joined.device.spki(),
                now,
            ),
            Err(VerifyError::WrongMesh)
        );
        std::fs::remove_dir_all(trusted_dir).unwrap();
        std::fs::remove_dir_all(attacker_dir).unwrap();
        std::fs::remove_dir_all(joiner_dir).unwrap();
    }

    #[test]
    fn statement_domains_cannot_be_substituted() {
        let now = 4_000_000;
        let dir = temp_dir("domains");
        let initialized = RootAuthority::init(&dir, "founder", now, 20_000).unwrap();
        let (_, member) = parse_member_bundle(initialized.credential.as_bytes()).unwrap();
        let root = Ed25519KeyPair::from_pkcs8(&initialized.authority.pkcs8).unwrap();
        let member_signed_as_delegation =
            sign_statement(&root, DELEGATION_DOMAIN, member.payload.clone()).unwrap();
        let forged = encode_member_bundle(
            &mesh_id(initialized.authority.root_spki()),
            &member_signed_as_delegation,
        );
        assert_eq!(
            verify(
                initialized.authority.root_spki(),
                Some(&forged),
                initialized.device.spki(),
                now,
            ),
            Err(VerifyError::BadSignature)
        );

        let mut authority = initialized.authority;
        let token = authority.create_invite(now, 20_000, Vec::new()).unwrap();
        let invite = parse_invite(token.expose_secret()).unwrap();
        let delegation_payload = invite.delegation.payload.clone();
        let delegation_signed_as_member =
            sign_statement(&root, MEMBER_DOMAIN, delegation_payload).unwrap();
        assert!(matches!(
            verify_delegation(authority.root_spki(), &delegation_signed_as_member, now),
            Err(VerifyError::BadSignature)
        ));

        let join_dir = temp_dir("domains-join");
        let joined = join_local(&join_dir, token.expose_secret(), "joiner", now).unwrap();
        let (_, _, first) = parse_first_bundle(joined.credential.as_bytes()).unwrap();
        let first_as_member = encode_member_bundle(&mesh_id(authority.root_spki()), &first);
        assert_eq!(
            verify(
                authority.root_spki(),
                Some(&first_as_member),
                joined.device.spki(),
                now,
            ),
            Err(VerifyError::BadSignature)
        );
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(join_dir).unwrap();
    }

    #[test]
    fn delegation_is_limited_to_one_bounded_first_credential() {
        let now = 5_000_000;
        let root_dir = temp_dir("delegation-root");
        let initialized = RootAuthority::init(&root_dir, "founder", now, 100_000).unwrap();
        let mut authority = initialized.authority;
        let token = authority.create_invite(now, 20_000, Vec::new()).unwrap();
        let invite = parse_invite(token.expose_secret()).unwrap();
        let delegation = parse_delegation(&invite.delegation.payload).unwrap();
        let delegate = Ed25519KeyPair::from_pkcs8(&invite.delegate_pkcs8).unwrap();
        let join_dir = temp_dir("delegation-join");
        let joined = join_local(&join_dir, token.expose_secret(), "joiner", now).unwrap();
        let wrong_tls_key = DeviceIdentity::generate().unwrap();
        assert_eq!(
            verify(
                authority.root_spki(),
                Some(joined.credential.as_bytes()),
                wrong_tls_key.spki(),
                now,
            ),
            Err(VerifyError::KeyMismatch)
        );

        let forged_member_payload = MemberPayload {
            mesh_id: delegation.mesh_id,
            device_spki: joined.device.spki().to_vec(),
            device_name: "joiner".into(),
            not_before: now,
            not_after: now + 10_000,
            serial: 99,
        };
        let forged_member = sign_statement(
            &delegate,
            MEMBER_DOMAIN,
            encode_member(&forged_member_payload).unwrap(),
        )
        .unwrap();
        let forged_member = encode_member_bundle(&delegation.mesh_id, &forged_member);
        assert_eq!(
            verify(
                authority.root_spki(),
                Some(&forged_member),
                joined.device.spki(),
                now,
            ),
            Err(VerifyError::BadSignature)
        );
        assert!(authority
            .renew(&forged_member, joined.device.spki(), now, 100_000)
            .is_err());
        assert!(matches!(
            authority.renew(
                joined.credential.as_bytes(),
                joined.device.spki(),
                now,
                100_000,
            ),
            Err(IdentityError::DelegationMisuse)
        ));

        let child_pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let child = Ed25519KeyPair::from_pkcs8(child_pkcs8.as_ref()).unwrap();
        let child_delegation_payload = DelegationPayload {
            mesh_id: delegation.mesh_id,
            delegate_spki: spki_from_raw(child.public_key().as_ref()),
            invite_id: [7; 16],
            not_after: delegation.not_after,
        };
        let child_delegation = sign_statement(
            &delegate,
            DELEGATION_DOMAIN,
            encode_delegation(&child_delegation_payload).unwrap(),
        )
        .unwrap();
        let child_first_payload = FirstPayload {
            mesh_id: delegation.mesh_id,
            device_spki: joined.device.spki().to_vec(),
            device_name: "joiner".into(),
            not_before: now,
            not_after: delegation.not_after,
            invite_id: [7; 16],
        };
        let child_first = sign_statement(
            &child,
            FIRST_DOMAIN,
            encode_first(&child_first_payload).unwrap(),
        )
        .unwrap();
        let delegated_again =
            encode_first_bundle(&delegation.mesh_id, &child_delegation, &child_first);
        assert_eq!(
            verify(
                authority.root_spki(),
                Some(&delegated_again),
                joined.device.spki(),
                now,
            ),
            Err(VerifyError::BadSignature)
        );

        let (_, delegation_statement, first_statement) =
            parse_first_bundle(joined.credential.as_bytes()).unwrap();
        let mut mismatched_invite = parse_first(&first_statement.payload).unwrap();
        mismatched_invite.invite_id[0] ^= 1;
        let mismatched_invite = sign_statement(
            &delegate,
            FIRST_DOMAIN,
            encode_first(&mismatched_invite).unwrap(),
        )
        .unwrap();
        let mismatched_invite = encode_first_bundle(
            &delegation.mesh_id,
            &delegation_statement,
            &mismatched_invite,
        );
        assert_eq!(
            verify(
                authority.root_spki(),
                Some(&mismatched_invite),
                joined.device.spki(),
                now,
            ),
            Err(VerifyError::DelegationMisuse)
        );

        let mut outliving = parse_first(&first_statement.payload).unwrap();
        outliving.not_after = delegation.not_after + 1;
        let outliving =
            sign_statement(&delegate, FIRST_DOMAIN, encode_first(&outliving).unwrap()).unwrap();
        let outliving = encode_first_bundle(&delegation.mesh_id, &delegation_statement, &outliving);
        assert_eq!(
            verify(
                authority.root_spki(),
                Some(&outliving),
                joined.device.spki(),
                now,
            ),
            Err(VerifyError::DelegationMisuse)
        );
        assert_eq!(
            verify(
                authority.root_spki(),
                Some(joined.credential.as_bytes()),
                joined.device.spki(),
                delegation.not_after + SKEW_MS,
            ),
            Err(VerifyError::DelegationExpired)
        );
        std::fs::remove_dir_all(root_dir).unwrap();
        std::fs::remove_dir_all(join_dir).unwrap();
    }

    #[test]
    fn validity_skew_edges_and_renewal_half_life_are_exact() {
        let not_before = 10_000_000;
        let validity = 1_000_000;
        let not_after = not_before + validity;
        let midpoint = not_before + validity / 2;
        let dir = temp_dir("time-boundaries");
        let initialized = RootAuthority::init(&dir, "founder", not_before, validity).unwrap();
        let check = |at| {
            verify(
                initialized.authority.root_spki(),
                Some(initialized.credential.as_bytes()),
                initialized.device.spki(),
                at,
            )
        };
        assert_eq!(
            check(not_before - SKEW_MS - 1),
            Err(VerifyError::NotYetValid)
        );
        assert!(check(not_before - SKEW_MS).is_ok());
        assert!(check(not_before).is_ok());
        assert!(check(not_after).is_ok());
        assert!(check(not_after + SKEW_MS - 1).is_ok());
        assert_eq!(check(not_after + SKEW_MS), Err(VerifyError::Expired));
        assert!(!renewal_due(initialized.credential.as_bytes(), midpoint).unwrap());
        assert!(renewal_due(initialized.credential.as_bytes(), midpoint + 1).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn first_redemption_retry_preserves_the_original_member_without_mutating_registry() {
        let now = 20_000_000;
        let root_dir = temp_dir("retry-root");
        let mut root = RootAuthority::init(&root_dir, "founder", now, 100_000)
            .unwrap()
            .authority;
        let invite = root.create_invite(now, 50_000, Vec::new()).unwrap();
        let first_dir = temp_dir("retry-first");
        let first = join_local(&first_dir, invite.expose_secret(), "first", now).unwrap();
        let issued = root
            .admit_first(
                first.credential.as_bytes(),
                first.device.spki(),
                now,
                100_000,
            )
            .unwrap();
        let registry = std::fs::read(root_dir.join(REGISTRY_FILE)).unwrap();

        // Simulate a process restart and a peer that never installed the Member.
        let mut root = RootAuthority::load(&root_dir).unwrap();
        let retry_at = now + 5_000;
        let retried = root
            .admit_first(
                first.credential.as_bytes(),
                first.device.spki(),
                retry_at,
                200_000,
            )
            .unwrap();
        assert!(
            retried.as_bytes() == issued.as_bytes(),
            "retry changed the signed Member credential"
        );
        let verified = verify(
            root.root_spki(),
            Some(retried.as_bytes()),
            first.device.spki(),
            retry_at,
        )
        .unwrap();
        assert_eq!(verified.not_after, now + 100_000);
        assert_eq!(
            std::fs::read(root_dir.join(REGISTRY_FILE)).unwrap(),
            registry
        );
        std::fs::remove_dir_all(root_dir).unwrap();
        std::fs::remove_dir_all(first_dir).unwrap();
    }

    #[test]
    fn first_redemption_retry_refuses_legacy_use_without_a_device_binding() {
        let now = 20_000_000;
        let root_dir = temp_dir("legacy-redemption-root");
        let first_dir = temp_dir("legacy-redemption-first");
        let mut root = RootAuthority::init(&root_dir, "founder", now, 100_000)
            .unwrap()
            .authority;
        let invite = root.create_invite(now, 60_000, Vec::new()).unwrap();
        let first = join_local(&first_dir, invite.expose_secret(), "first", now).unwrap();
        root.admit_first(
            first.credential.as_bytes(),
            first.device.spki(),
            now,
            100_000,
        )
        .unwrap();
        let path = root_dir.join(REGISTRY_FILE);
        let mut legacy: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("redemptions")
            .unwrap();
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let mut root = RootAuthority::load(&root_dir).unwrap();
        assert_eq!(
            root.admit_first(
                first.credential.as_bytes(),
                first.device.spki(),
                now + 1,
                100_000
            )
            .unwrap_err(),
            IdentityError::InviteUsed,
        );
        std::fs::remove_dir_all(root_dir).unwrap();
        std::fs::remove_dir_all(first_dir).unwrap();
    }

    #[test]
    fn first_redemption_registry_publish_contains_both_use_and_the_issued_member() {
        let now = 20_000_000;
        let root_dir = temp_dir("atomic-redemption-root");
        let first_dir = temp_dir("atomic-redemption-first");
        let mut root = RootAuthority::init(&root_dir, "founder", now, 100_000)
            .unwrap()
            .authority;
        let invite = root.create_invite(now, 60_000, Vec::new()).unwrap();
        let first = join_local(&first_dir, invite.expose_secret(), "first", now).unwrap();
        let registry_path = root_dir.join(REGISTRY_FILE);
        let initial_registry = std::fs::read(&registry_path).unwrap();

        // Until the one registry rename, neither redemption nor issuance is visible.
        TEST_ATOMIC_WRITE_FAILURE.set(Some((
            registry_path.clone(),
            AtomicWriteFailure::BeforeRename,
        )));
        assert_eq!(
            root.admit_first(
                first.credential.as_bytes(),
                first.device.spki(),
                now,
                10_000
            )
            .unwrap_err(),
            IdentityError::Io
        );
        assert!(TEST_ATOMIC_WRITE_FAILURE.take().is_none());
        assert_eq!(std::fs::read(&registry_path).unwrap(), initial_registry);

        // Simulate losing the result immediately after the registry rename.
        let mut root = RootAuthority::load(&root_dir).unwrap();
        TEST_ATOMIC_WRITE_FAILURE.set(Some((
            registry_path.clone(),
            AtomicWriteFailure::AfterRename,
        )));
        assert_eq!(
            root.admit_first(
                first.credential.as_bytes(),
                first.device.spki(),
                now,
                10_000
            )
            .unwrap_err(),
            IdentityError::Io
        );
        assert!(TEST_ATOMIC_WRITE_FAILURE.take().is_none());
        let published_registry = std::fs::read(&registry_path).unwrap();
        assert_ne!(published_registry, initial_registry);

        let mut root = RootAuthority::load(&root_dir).unwrap();
        let retry_at = now + 1_000;
        let member = root
            .admit_first(
                first.credential.as_bytes(),
                first.device.spki(),
                retry_at,
                100_000,
            )
            .unwrap();
        let (_, statement) = parse_member_bundle(member.as_bytes()).unwrap();
        let payload = parse_member(&statement.payload).unwrap();
        assert_eq!(
            (payload.not_before, payload.not_after, payload.serial),
            (now, now + 10_000, 2)
        );
        assert_eq!(std::fs::read(&registry_path).unwrap(), published_registry);
        assert_eq!(
            root.admit_first(
                first.credential.as_bytes(),
                first.device.spki(),
                now + 10_000 + SKEW_MS,
                100_000
            )
            .unwrap_err(),
            IdentityError::InviteExpired
        );
        assert_eq!(std::fs::read(&registry_path).unwrap(), published_registry);

        std::fs::remove_dir_all(root_dir).unwrap();
        std::fs::remove_dir_all(first_dir).unwrap();
    }

    #[test]
    fn first_redemption_retry_refuses_other_devices_and_post_redemption_revocations() {
        let now = 20_000_000;
        let root_dir = temp_dir("retry-revoked-root");
        let mut root = RootAuthority::init(&root_dir, "founder", now, 100_000)
            .unwrap()
            .authority;
        for revoked in ["device", "invite", "delegate", "root"] {
            let invite = root.create_invite(now, 50_000, Vec::new()).unwrap();
            let first_dir = temp_dir("retry-revoked-first");
            let first = join_local(&first_dir, invite.expose_secret(), "first", now).unwrap();
            let second_dir = temp_dir("retry-other-device");
            let second = join_local(&second_dir, invite.expose_secret(), "second", now).unwrap();
            root.admit_first(
                first.credential.as_bytes(),
                first.device.spki(),
                now,
                100_000,
            )
            .unwrap();
            assert_eq!(
                root.admit_first(
                    second.credential.as_bytes(),
                    second.device.spki(),
                    now,
                    100_000
                )
                .unwrap_err(),
                IdentityError::InviteUsed
            );
            match revoked {
                "device" => root.revoke(first.device.spki()).unwrap(),
                "invite" => root.revoke_invite(&root.last_invite_id().unwrap()).unwrap(),
                "delegate" => {
                    let invite = parse_invite(invite.expose_secret()).unwrap();
                    let delegation = parse_delegation(&invite.delegation.payload).unwrap();
                    root.revoke(&delegation.delegate_spki).unwrap();
                }
                "root" => root
                    .revoke_fingerprint(&fingerprint(root.root_spki()))
                    .unwrap(),
                _ => unreachable!(),
            }
            assert_eq!(
                root.admit_first(
                    first.credential.as_bytes(),
                    first.device.spki(),
                    now + 1,
                    100_000
                )
                .unwrap_err(),
                IdentityError::Revoked,
                "{revoked} revocation",
            );
            let verified = verify(
                root.root_spki(),
                Some(first.credential.as_bytes()),
                first.device.spki(),
                now + 1,
            )
            .unwrap();
            assert_eq!(
                RootAuthority::check_peer(&root_dir, root.root_spki(), &verified, false, now + 1),
                Err(IdentityError::Revoked),
                "{revoked} revocation in the handshake admission gate",
            );
            std::fs::remove_dir_all(first_dir).unwrap();
            std::fs::remove_dir_all(second_dir).unwrap();
        }
        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[test]
    fn root_registry_enforces_admission_renewal_revocation_and_invite_use() {
        let now = 20_000_000;
        let root_dir = temp_dir("registry-root");
        let initialized = RootAuthority::init(&root_dir, "founder", now, 100_000).unwrap();
        let mut authority = initialized.authority;
        let token = authority.create_invite(now, 50_000, Vec::new()).unwrap();
        let first_dir = temp_dir("registry-first");
        let first = join_local(&first_dir, token.expose_secret(), "member-a", now).unwrap();
        let second_dir = temp_dir("registry-second");
        let second = join_local(&second_dir, token.expose_secret(), "member-b", now).unwrap();
        let member = authority
            .admit_first(first.credential.as_bytes(), first.device.spki(), now, 1_000)
            .unwrap();
        assert!(matches!(
            authority.admit_first(
                second.credential.as_bytes(),
                second.device.spki(),
                now,
                1_000,
            ),
            Err(IdentityError::InviteUsed)
        ));
        assert!(authority
            .renew(
                member.as_bytes(),
                first.device.spki(),
                now + 1_000 + SKEW_MS,
                100_000,
            )
            .is_ok());

        let unknown = DeviceIdentity::generate().unwrap();
        let root = Ed25519KeyPair::from_pkcs8(&authority.pkcs8).unwrap();
        let unknown_payload = MemberPayload {
            mesh_id: mesh_id(authority.root_spki()),
            device_spki: unknown.spki().to_vec(),
            device_name: "unknown".into(),
            not_before: now,
            not_after: now + 100_000,
            serial: 999,
        };
        let unknown_statement = sign_statement(
            &root,
            MEMBER_DOMAIN,
            encode_member(&unknown_payload).unwrap(),
        )
        .unwrap();
        let unknown_credential =
            encode_member_bundle(&mesh_id(authority.root_spki()), &unknown_statement);
        assert!(matches!(
            authority.renew(&unknown_credential, unknown.spki(), now, 100_000,),
            Err(IdentityError::UnknownMember)
        ));

        authority.revoke(first.device.spki()).unwrap();
        authority = RootAuthority::load(&root_dir).unwrap();
        assert!(!authority
            .list()
            .iter()
            .any(|member| member.spki == first.device.spki()));
        assert!(matches!(
            authority.renew(member.as_bytes(), first.device.spki(), now, 100_000,),
            Err(IdentityError::Revoked)
        ));

        let expiring = authority.create_invite(now, 1_000, Vec::new()).unwrap();
        let expiring_dir = temp_dir("registry-expiring");
        let expiring_joiner =
            join_local(&expiring_dir, expiring.expose_secret(), "late", now).unwrap();
        assert!(matches!(
            authority.admit_first(
                expiring_joiner.credential.as_bytes(),
                expiring_joiner.device.spki(),
                now + 1_000 + SKEW_MS,
                100_000,
            ),
            Err(IdentityError::InviteExpired)
        ));

        std::fs::remove_dir_all(root_dir).unwrap();
        std::fs::remove_dir_all(first_dir).unwrap();
        std::fs::remove_dir_all(second_dir).unwrap();
        std::fs::remove_dir_all(expiring_dir).unwrap();
    }

    #[test]
    fn a_renamed_device_is_issued_credentials_under_its_new_name() {
        let now = 30_000_000;
        let dir = temp_dir("rename-root");
        let mut mesh = RootAuthority::init(&dir, "founder", now, 100_000).unwrap();
        let spki = mesh.device.spki().to_vec();
        let fp = fingerprint(&spki);
        let held = mesh.credential.as_bytes();
        assert_eq!(issued_member_name(held).as_deref(), Some("founder"));

        // A name is matched without regard to case.
        assert_eq!(
            mesh.authority.rename_member("FOUNDER", "elder"),
            Ok((fp.clone(), "founder".to_string()))
        );
        assert_eq!(mesh.authority.member_name(&spki).as_deref(), Some("elder"));
        let reloaded = RootAuthority::load(&dir).unwrap();
        assert_eq!(reloaded.member_name(&spki).as_deref(), Some("elder"));
        // The credential the device holds is as it was; the next ones are
        // issued under the new name.
        assert_eq!(issued_member_name(held).as_deref(), Some("founder"));
        let renewed = mesh.authority.renew(held, &spki, now + 1, 100_000).unwrap();
        assert_eq!(
            issued_member_name(renewed.as_bytes()).as_deref(),
            Some("elder")
        );
        let issued = mesh.authority.issue_for(&spki, now + 2, 100_000).unwrap();
        let verified = verify(
            mesh.authority.root_spki(),
            Some(issued.as_bytes()),
            &spki,
            now + 2,
        );
        assert_eq!(verified.unwrap().name, "elder");

        for (name, refusal) in [
            ("elder", "is already named elder"),
            ("", "must not be empty"),
        ] {
            let error = mesh.authority.rename_member(&fp, name).unwrap_err();
            assert!(error.contains(refusal), "{error}");
        }
        mesh.authority.revoke_fingerprint(&fp).unwrap();
        let error = mesh.authority.rename_member(&fp, "ghost").unwrap_err();
        assert!(error.contains("(elder) is revoked"), "{error}");
        assert_eq!(mesh.authority.member_name(&spki), None);
        assert!(RootAuthority::load(&dir).unwrap().list().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_device_name_is_bounded_text_without_control_characters() {
        let longest = "n".repeat(MAX_DEVICE_NAME_BYTES);
        let wide = "漢".repeat(MAX_DEVICE_NAME_BYTES / 3);
        for name in [
            "leaf",
            "Cube.local",
            "my laptop",
            "büro \"quoted\"",
            &longest,
            &wide,
        ] {
            assert_eq!(device_name_fault(name), None, "{name:?}");
        }
        let too_long = "device name must be at most 255 bytes long";
        let breaks = "device name must not contain control characters or line breaks";
        for (name, fault) in [
            ("", "device name must not be empty"),
            (&*format!("{longest}n"), too_long),
            (&*format!("{wide}漢"), too_long),
            ("two\nlines", breaks),
            ("carriage\rreturn", breaks),
            ("tab\tstop", breaks),
            ("clear\u{1b}[2K", breaks),
            ("delete\u{7f}", breaks),
            ("csi\u{9b}2K", breaks),
            ("next\u{2028}line", breaks),
            ("next\u{2029}paragraph", breaks),
        ] {
            assert_eq!(device_name_fault(name), Some(fault), "{name:?}");
        }
    }

    #[test]
    fn a_name_no_device_may_have_enters_no_registry() {
        let now = 40_000_000;
        let bad = "two\nlines";
        let fault = IdentityError::InvalidName(
            "device name must not contain control characters or line breaks",
        );
        let root_dir = temp_dir("names-root");
        assert_eq!(
            RootAuthority::init(&root_dir, bad, now, 100_000).err(),
            Some(fault)
        );
        assert!(!root_dir.exists());
        let mut mesh = RootAuthority::init(&root_dir, "founder", now, 100_000).unwrap();
        let token = mesh
            .authority
            .create_invite(now, 50_000, Vec::new())
            .unwrap();
        let joiner_dir = temp_dir("names-joiner");
        assert_eq!(
            join_local(&joiner_dir, token.expose_secret(), bad, now).err(),
            Some(fault)
        );
        assert!(!joiner_dir.exists());

        // A device that wrote such a name into its invite credential by
        // other means is not admitted, and its invite is not used up.
        let invite = parse_invite(token.expose_secret()).unwrap();
        let delegation = verify_delegation(&invite.root_spki, &invite.delegation, now).unwrap();
        let delegate = Ed25519KeyPair::from_pkcs8(&invite.delegate_pkcs8).unwrap();
        let device = DeviceIdentity::generate().unwrap();
        let first = FirstPayload {
            mesh_id: delegation.mesh_id,
            device_spki: device.spki().to_vec(),
            device_name: bad.into(),
            not_before: now,
            not_after: delegation.not_after,
            invite_id: delegation.invite_id,
        };
        let statement =
            sign_statement(&delegate, FIRST_DOMAIN, encode_first(&first).unwrap()).unwrap();
        let presented = encode_first_bundle(&delegation.mesh_id, &invite.delegation, &statement);
        let refused = mesh
            .authority
            .admit_first(&presented, device.spki(), now, 100_000);
        assert_eq!(refused.err(), Some(fault));
        assert_eq!(RootAuthority::load(&root_dir).unwrap().list().len(), 1);
        let joined = join_local(&joiner_dir, token.expose_secret(), "member", now).unwrap();
        let admitted = mesh.authority.admit_first(
            joined.credential.as_bytes(),
            joined.device.spki(),
            now,
            100_000,
        );
        assert!(admitted.is_ok());

        // A root restored into a clean home names its new device the same way.
        let backup = mesh.authority.export_root("backup passphrase").unwrap();
        let restored_dir = temp_dir("names-restored");
        let restored = restore_root(
            &restored_dir,
            &backup,
            "backup passphrase",
            bad,
            now,
            100_000,
        );
        assert_eq!(restored.err(), Some(fault));
        assert!(!restored_dir.exists());
        std::fs::remove_dir_all(root_dir).unwrap();
        std::fs::remove_dir_all(joiner_dir).unwrap();
    }

    #[test]
    fn a_device_named_by_an_earlier_version_can_still_import_the_root() {
        let now = 50_000_000;
        let root_dir = temp_dir("old-name-root");
        let mut mesh = RootAuthority::init(&root_dir, "founder", now, 100_000).unwrap();
        // The backup is from before the device joined: it does not list it.
        let backup = mesh.authority.export_root("backup passphrase").unwrap();
        let token = mesh
            .authority
            .create_invite(now, 50_000, Vec::new())
            .unwrap();
        let member_dir = temp_dir("old-name-member");
        let joined = join_local(&member_dir, token.expose_secret(), "member", now).unwrap();
        // An earlier version issued a credential under any name.
        let old_name = format!("tab\tstop {}", "n".repeat(MAX_DEVICE_NAME_BYTES));
        let spki = joined.device.spki();
        let credential = mesh
            .authority
            .issue_member(spki, &old_name, now, 100_000)
            .unwrap();
        let root_spki = mesh.authority.root_spki();
        install_own_member(&member_dir, root_spki, spki, credential.as_bytes(), now, 0).unwrap();

        let restored = restore_root(
            &member_dir,
            &backup,
            "backup passphrase",
            "ignored",
            now + 1,
            100_000,
        );
        let restored = restored.unwrap_or_else(|error| panic!("the import was refused: {error}"));
        let listed = restored
            .list()
            .into_iter()
            .find(|member| member.spki == spki);
        assert_eq!(listed.map(|member| member.name), Some(old_name.clone()));
        let MeshIdentity::Ready(loaded) = load_mesh(&member_dir) else {
            panic!("the device lost its identity");
        };
        assert!(loaded.root.is_some());
        assert_eq!(loaded.name, old_name);
        std::fs::remove_dir_all(root_dir).unwrap();
        std::fs::remove_dir_all(member_dir).unwrap();
    }

    #[test]
    fn uppercase_fingerprints_revoke_once_and_remove_the_cached_credential() {
        let dir = temp_dir("uppercase-revoke");
        let now_ms = 1_000_000;
        let mut mesh = RootAuthority::init(&dir, "root", now_ms, 86_400_000).unwrap();
        let spki = mesh.device.spki();
        let fp = fingerprint(spki);
        store_issued(&dir, &fp, mesh.credential.as_bytes()).unwrap();
        mesh.authority
            .revoke_fingerprint(&fp.to_ascii_uppercase())
            .unwrap();
        assert!(
            !load_issued(&dir).contains_key(&fp),
            "revoked credential was retained"
        );
        assert_eq!(
            store_issued(&dir, &fp, mesh.credential.as_bytes()),
            Err(IdentityError::Revoked)
        );
        assert_eq!(
            mesh.authority
                .find_spki_for_fingerprint(&fp.to_ascii_uppercase())
                .unwrap(),
            spki
        );
        mesh.authority
            .revoke_fingerprint(&fp.to_ascii_uppercase())
            .unwrap();
        assert_eq!(RootAuthority::load(&dir).unwrap().registry.revoked, [fp]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removing_from_a_corrupt_issued_cache_leaves_a_valid_version() {
        let dir = temp_dir("corrupt-issued");
        let mut mesh = RootAuthority::init(&dir, "root", 1_000_000, 86_400_000).unwrap();
        let path = dir.join(ISSUED_FILE);
        std::fs::write(&path, b"corrupt").unwrap();
        mesh.authority
            .revoke_fingerprint(&fingerprint(mesh.device.spki()))
            .unwrap();
        let parsed: IssuedFile = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(parsed.version, 1);
        assert!(parsed.credentials.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn issued_cache_mutations_wait_for_the_registry_lock() {
        let home = temp_dir("issued-lock");
        std::fs::create_dir_all(&home).unwrap();
        let dir = home.join("mesh");
        let mesh = RootAuthority::init(&dir, "root", 1_000_000, 86_400_000).unwrap();
        let fp = fingerprint(mesh.device.spki());
        for remove in [false, true] {
            let holder = RegistryLock::acquire(&dir).unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let (dir, fp, credential) =
                (dir.clone(), fp.clone(), mesh.credential.as_bytes().to_vec());
            let mut root = RootAuthority::load(&dir).unwrap();
            let worker = std::thread::spawn(move || {
                let result = if remove {
                    root.revoke_fingerprint(&fp)
                } else {
                    store_issued(&dir, &fp, &credential)
                };
                tx.send(result).unwrap();
            });
            let early = rx.recv_timeout(std::time::Duration::from_millis(400));
            drop(holder);
            assert!(
                matches!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout)),
                "cache mutation bypassed the registry lock: {early:?}"
            );
            rx.recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
                .unwrap();
            worker.join().unwrap();
        }
        assert!(load_issued(&dir).is_empty());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_stale_registry_writer_cannot_recreate_the_mesh_after_leave_wins() {
        let home = temp_dir("leave-before-registry-writer");
        let dir = home.join("mesh");
        let mut mesh = RootAuthority::init(&dir, "root", 1_000_000, 100_000).unwrap();
        // Force the ordering: a writer retains its loaded authority, but leave
        // finishes before the writer gets a chance to take the sidecar lock.
        let lock = RegistryLock::acquire(&dir).unwrap();
        forget_mesh(&dir, &lock).unwrap();
        drop(lock);
        assert!(!dir.exists());
        assert!(mesh.authority.revoke(mesh.device.spki()).is_err());
        assert!(
            !dir.exists(),
            "stale writer resurrected the removed mesh directory"
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn issued_cache_cannot_recreate_a_forgotten_mesh() {
        let dir = temp_dir("forget-issued");
        let mesh = RootAuthority::init(&dir, "root", 1_000_000, 86_400_000).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(store_issued(
            &dir,
            &fingerprint(mesh.device.spki()),
            mesh.credential.as_bytes()
        )
        .is_err());
        assert!(!dir.exists());
    }

    #[test]
    fn revoked_device_cannot_reenter_with_a_fresh_invite() {
        let now = 25_000_000;
        let root_dir = temp_dir("revoked-readmission-root");
        let initialized = RootAuthority::init(&root_dir, "founder", now, 100_000).unwrap();
        let mut authority = initialized.authority;
        let original_token = authority.create_invite(now, 50_000, Vec::new()).unwrap();
        let original_dir = temp_dir("revoked-readmission-original");
        let original =
            join_local(&original_dir, original_token.expose_secret(), "member", now).unwrap();
        authority
            .admit_first(
                original.credential.as_bytes(),
                original.device.spki(),
                now,
                100_000,
            )
            .unwrap();
        authority.revoke(original.device.spki()).unwrap();

        let fresh_token = authority.create_invite(now, 50_000, Vec::new()).unwrap();
        let invite = parse_invite(fresh_token.expose_secret()).unwrap();
        let delegation = parse_delegation(&invite.delegation.payload).unwrap();
        let delegate = Ed25519KeyPair::from_pkcs8(&invite.delegate_pkcs8).unwrap();
        let forged_first = FirstPayload {
            mesh_id: delegation.mesh_id,
            device_spki: original.device.spki().to_vec(),
            device_name: "member".into(),
            not_before: now,
            not_after: delegation.not_after,
            invite_id: delegation.invite_id,
        };
        let forged_first = sign_statement(
            &delegate,
            FIRST_DOMAIN,
            encode_first(&forged_first).unwrap(),
        )
        .unwrap();
        let forged_bundle =
            encode_first_bundle(&delegation.mesh_id, &invite.delegation, &forged_first);
        assert!(matches!(
            authority.admit_first(&forged_bundle, original.device.spki(), now, 100_000,),
            Err(IdentityError::Revoked)
        ));

        let replacement_dir = temp_dir("revoked-readmission-replacement");
        let replacement = join_local(
            &replacement_dir,
            fresh_token.expose_secret(),
            "replacement",
            now,
        )
        .unwrap();
        assert!(authority
            .admit_first(
                replacement.credential.as_bytes(),
                replacement.device.spki(),
                now,
                100_000,
            )
            .is_ok());

        std::fs::remove_dir_all(root_dir).unwrap();
        std::fs::remove_dir_all(original_dir).unwrap();
        std::fs::remove_dir_all(replacement_dir).unwrap();
    }

    #[test]
    fn encrypted_root_export_import_preserves_registry_and_is_atomic_on_bad_passphrase() {
        let now = 30_000_000;
        let root_dir = temp_dir("export-root");
        let initialized = RootAuthority::init(&root_dir, "founder", now, 100_000).unwrap();
        let mut authority = initialized.authority;
        let used_token = authority.create_invite(now, 50_000, Vec::new()).unwrap();
        let member_dir = temp_dir("export-member");
        let member = join_local(&member_dir, used_token.expose_secret(), "revoked", now).unwrap();
        let member_credential = authority
            .admit_first(
                member.credential.as_bytes(),
                member.device.spki(),
                now,
                100_000,
            )
            .unwrap();
        authority.revoke(member.device.spki()).unwrap();
        let backup = authority
            .export_root("correct horse battery staple")
            .unwrap();
        let second_backup = authority
            .export_root("correct horse battery staple")
            .unwrap();
        let first_parts = parse_backup_parts(backup.expose_secret()).unwrap();
        let second_parts = parse_backup_parts(second_backup.expose_secret()).unwrap();
        assert_ne!(first_parts.salt, second_parts.salt);
        assert_ne!(first_parts.nonce, second_parts.nonce);
        assert_ne!(first_parts.ciphertext, second_parts.ciphertext);

        let absent_wrong_dir = temp_dir("export-wrong-pass-absent");
        assert!(matches!(
            RootAuthority::import_root(&absent_wrong_dir, &backup, "wrong passphrase"),
            Err(IdentityError::InvalidPassphrase)
        ));
        assert!(!absent_wrong_dir.exists());

        let wrong_dir = temp_dir("export-wrong-pass");
        std::fs::create_dir_all(&wrong_dir).unwrap();
        std::fs::write(wrong_dir.join("sentinel"), b"unchanged").unwrap();
        assert!(matches!(
            RootAuthority::import_root(&wrong_dir, &backup, "wrong passphrase"),
            Err(IdentityError::InvalidPassphrase)
        ));
        assert_eq!(std::fs::read_dir(&wrong_dir).unwrap().count(), 1);
        assert_eq!(
            std::fs::read(wrong_dir.join("sentinel")).unwrap(),
            b"unchanged"
        );

        let imported_dir = temp_dir("export-imported");
        let mut imported =
            RootAuthority::import_root(&imported_dir, &backup, "correct horse battery staple")
                .unwrap();
        assert_eq!(imported.root_spki(), authority.root_spki());
        assert!(!imported
            .list()
            .iter()
            .any(|candidate| candidate.spki == member.device.spki()));
        assert!(matches!(
            imported.renew(
                member_credential.as_bytes(),
                member.device.spki(),
                now,
                100_000,
            ),
            Err(IdentityError::Revoked)
        ));
        let replay_dir = temp_dir("export-replay");
        let replay = join_local(&replay_dir, used_token.expose_secret(), "replay", now).unwrap();
        assert!(matches!(
            imported.admit_first(
                replay.credential.as_bytes(),
                replay.device.spki(),
                now,
                100_000,
            ),
            Err(IdentityError::InviteUsed)
        ));

        let fresh_token = imported.create_invite(now, 50_000, Vec::new()).unwrap();
        let fresh_dir = temp_dir("export-fresh");
        let fresh = join_local(&fresh_dir, fresh_token.expose_secret(), "fresh", now).unwrap();
        let credential = imported
            .admit_first(
                fresh.credential.as_bytes(),
                fresh.device.spki(),
                now,
                100_000,
            )
            .unwrap();
        assert!(verify(
            authority.root_spki(),
            Some(credential.as_bytes()),
            fresh.device.spki(),
            now,
        )
        .is_ok());

        for dir in [
            root_dir,
            member_dir,
            wrong_dir,
            imported_dir,
            replay_dir,
            fresh_dir,
        ] {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn root_restore_rolls_back_each_failed_write_to_an_existing_member() {
        let now = 1_000_000;
        let source = temp_dir("restore-write-failure-source");
        let target = temp_dir("restore-write-failure-target");
        let mut root = RootAuthority::init(&source, "founder", now, 86_400_000)
            .unwrap()
            .authority;
        let invite = root.create_invite(now, 60_000, Vec::new()).unwrap();
        let member = join_local(&target, invite.expose_secret(), "existing", now).unwrap();
        let backup = root.export_root("backup passphrase").unwrap();
        let snapshot = || {
            let mut files: Vec<_> = std::fs::read_dir(&target)
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    (entry.file_name(), std::fs::read(entry.path()).unwrap())
                })
                .collect();
            files.sort();
            files
        };
        let original = snapshot();

        for file in [REGISTRY_FILE, MEMBERSHIP_FILE, ROOT_KEY_FILE] {
            // Return I/O failure after publication, as if syncing the directory failed.
            TEST_ATOMIC_WRITE_FAILURE
                .set(Some((target.join(file), AtomicWriteFailure::AfterRename)));
            assert_eq!(
                restore_root(
                    &target,
                    &backup,
                    "backup passphrase",
                    "ignored",
                    now,
                    86_400_000
                )
                .unwrap_err(),
                IdentityError::Io,
            );
            assert!(
                TEST_ATOMIC_WRITE_FAILURE.take().is_none(),
                "never reached {file}"
            );
            assert_eq!(snapshot(), original, "restore did not roll back {file}");
            let MeshIdentity::Ready(loaded) = load_mesh(&target) else {
                panic!("failed restore damaged the existing identity");
            };
            assert_eq!(loaded.device.spki(), member.device.spki());
            assert!(loaded.root.is_none());
            assert_eq!(loaded.kind, CredentialKind::First);
        }

        restore_root(
            &target,
            &backup,
            "backup passphrase",
            "ignored",
            now,
            86_400_000,
        )
        .unwrap();
        let MeshIdentity::Ready(loaded) = load_mesh(&target) else {
            panic!("unfaulted restore did not install the root identity");
        };
        assert!(loaded.root.is_some());
        assert_eq!(loaded.kind, CredentialKind::Member);
        assert_eq!(loaded.device.spki(), member.device.spki());
        std::fs::remove_dir_all(source).unwrap();
        std::fs::remove_dir_all(target).unwrap();
    }

    #[test]
    fn root_restore_repairs_an_interrupted_publication_but_refuses_an_intact_other_mesh() {
        let now = 1_000_000;
        let source = temp_dir("restore-interrupted-source");
        let target = temp_dir("restore-interrupted-target");
        let foreign = temp_dir("restore-foreign");
        let root = RootAuthority::init(&source, "root", now, 86_400_000)
            .unwrap()
            .authority;
        let other = RootAuthority::init(&foreign, "other", now, 86_400_000)
            .unwrap()
            .authority;
        let backup = root.export_root("backup passphrase").unwrap();
        let other_backup = other.export_root("backup passphrase").unwrap();
        let restore = |backup| {
            restore_root(
                &target,
                backup,
                "backup passphrase",
                "ignored",
                now,
                86_400_000,
            )
        };
        let mut root = root;
        let invite = root.create_invite(now, 60_000, Vec::new()).unwrap();
        let device = join_local(&target, invite.expose_secret(), "leaf", now)
            .unwrap()
            .device;
        restore(&backup).unwrap();

        assert_eq!(
            restore(&other_backup).unwrap_err(),
            IdentityError::WrongMesh
        );
        // Registry and refreshed Member reached disk; the last-published
        // root marker did not. The original device and trust files survived.
        std::fs::remove_file(target.join(ROOT_KEY_FILE)).unwrap();
        assert_eq!(
            restore(&other_backup).unwrap_err(),
            IdentityError::WrongMesh
        );
        restore(&backup).unwrap();
        let MeshIdentity::Ready(loaded) = load_mesh(&target) else {
            panic!("restore did not recover")
        };
        assert!(loaded.root.is_some());
        assert_eq!(loaded.kind, CredentialKind::Member);
        assert_eq!(loaded.device.spki(), device.spki());

        for dir in [source, target, foreign] {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn root_restore_refuses_an_existing_device_revoked_in_the_backup() {
        let now = 1_000_000;
        let source = temp_dir("restore-revoked-source");
        let target = temp_dir("restore-revoked-target");
        let mut root = RootAuthority::init(&source, "root", now, 86_400_000)
            .unwrap()
            .authority;
        let invite = root.create_invite(now, 60_000, Vec::new()).unwrap();
        let device = join_local(&target, invite.expose_secret(), "leaf", now)
            .unwrap()
            .device;
        root.revoke(device.spki()).unwrap();
        let backup = root.export_root("backup passphrase").unwrap();
        assert!(matches!(
            restore_root(
                &target,
                &backup,
                "backup passphrase",
                "ignored",
                now,
                86_400_000
            ),
            Err(IdentityError::Revoked),
        ));
        let MeshIdentity::Ready(loaded) = load_mesh(&target) else {
            panic!("refusal changed existing identity")
        };
        assert!(loaded.root.is_none());
        assert_eq!(loaded.kind, CredentialKind::First);
        std::fs::remove_dir_all(source).unwrap();
        std::fs::remove_dir_all(target).unwrap();
    }

    #[test]
    fn interrupted_multi_file_creation_is_atomic() {
        let now = 35_000_000;
        let root_dir = temp_dir("atomic-source");
        let mut initialized = RootAuthority::init(&root_dir, "founder", now, 100_000).unwrap();
        let token = initialized
            .authority
            .create_invite(now, 50_000, Vec::new())
            .unwrap();
        let backup = initialized.authority.export_root("passphrase").unwrap();

        let join_dir = temp_dir("atomic-join");
        test_fail_commit_after_files(Some(1));
        let join_result = join_local(&join_dir, token.expose_secret(), "joiner", now);
        test_fail_commit_after_files(None);
        assert!(join_result.is_err());
        assert!(!join_dir.exists());

        let import_dir = temp_dir("atomic-import");
        test_fail_commit_after_files(Some(1));
        let import_result = RootAuthority::import_root(&import_dir, &backup, "passphrase");
        test_fail_commit_after_files(None);
        assert!(import_result.is_err());
        assert!(!import_dir.exists());

        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[test]
    fn concurrent_authorities_merge_registry_updates_under_lock() {
        let now = 37_000_000;
        let root_dir = temp_dir("concurrent-root");
        let initialized = RootAuthority::init(&root_dir, "founder", now, 100_000).unwrap();
        let mut setup = initialized.authority;

        let token_a = setup.create_invite(now, 50_000, Vec::new()).unwrap();
        let dir_a = temp_dir("concurrent-a");
        let member_a = join_local(&dir_a, token_a.expose_secret(), "a", now).unwrap();
        let credential_a = setup
            .admit_first(
                member_a.credential.as_bytes(),
                member_a.device.spki(),
                now,
                100_000,
            )
            .unwrap();

        let token_b = setup.create_invite(now, 50_000, Vec::new()).unwrap();
        let dir_b = temp_dir("concurrent-b");
        let member_b = join_local(&dir_b, token_b.expose_secret(), "b", now).unwrap();
        let credential_b = setup
            .admit_first(
                member_b.credential.as_bytes(),
                member_b.device.spki(),
                now,
                100_000,
            )
            .unwrap();

        let mut authority_a = RootAuthority::load(&root_dir).unwrap();
        let mut authority_b = RootAuthority::load(&root_dir).unwrap();
        authority_a.revoke(member_a.device.spki()).unwrap();
        authority_b.revoke(member_b.device.spki()).unwrap();

        let mut final_authority = RootAuthority::load(&root_dir).unwrap();
        assert!(matches!(
            final_authority.renew(
                credential_a.as_bytes(),
                member_a.device.spki(),
                now,
                100_000,
            ),
            Err(IdentityError::Revoked)
        ));
        assert!(matches!(
            final_authority.renew(
                credential_b.as_bytes(),
                member_b.device.spki(),
                now,
                100_000,
            ),
            Err(IdentityError::Revoked)
        ));

        std::fs::remove_dir_all(root_dir).unwrap();
        std::fs::remove_dir_all(dir_a).unwrap();
        std::fs::remove_dir_all(dir_b).unwrap();
    }

    #[test]
    fn oversized_registry_name_in_backup_is_rejected_without_panic() {
        let now = 39_000_000;
        let root_dir = temp_dir("oversized-root");
        let mut initialized = RootAuthority::init(&root_dir, "founder", now, 100_000).unwrap();
        initialized.authority.registry.members[0].name = "x".repeat(u16::MAX as usize + 1);
        let malicious_registry = serde_json::to_vec(&initialized.authority.registry).unwrap();
        let backup = encrypt_root_backup(
            &initialized.authority.pkcs8,
            &malicious_registry,
            "passphrase",
        )
        .unwrap();
        let import_dir = temp_dir("oversized-import");
        assert!(matches!(
            RootAuthority::import_root(&import_dir, &backup, "passphrase"),
            Err(IdentityError::Malformed)
        ));
        assert!(!import_dir.exists());
        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn identity_directories_and_files_are_owner_only() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let now = 40_000_000;
        let root_dir = temp_dir("modes-root");
        std::fs::create_dir_all(&root_dir).unwrap();
        std::fs::set_permissions(&root_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        test_reset_created_mode();
        let initialized = RootAuthority::init(&root_dir, "founder", now, 100_000).unwrap();
        assert_eq!(test_last_created_mode(), 0o600);
        assert_eq!(std::fs::metadata(&root_dir).unwrap().mode() & 0o777, 0o700);
        for file in [
            ROOT_KEY_FILE,
            DEVICE_KEY_FILE,
            REGISTRY_FILE,
            MEMBERSHIP_FILE,
        ] {
            assert_eq!(
                std::fs::metadata(root_dir.join(file)).unwrap().mode() & 0o777,
                0o600,
                "{file} was not owner-only"
            );
        }

        let mut authority = initialized.authority;
        let token = authority.create_invite(now, 50_000, Vec::new()).unwrap();
        let join_dir = temp_dir("modes-join");
        std::fs::create_dir_all(&join_dir).unwrap();
        std::fs::set_permissions(&join_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        join_local(&join_dir, token.expose_secret(), "joiner", now).unwrap();
        assert_eq!(std::fs::metadata(&join_dir).unwrap().mode() & 0o777, 0o700);
        for file in [DEVICE_KEY_FILE, MEMBERSHIP_FILE, TRUST_FILE] {
            assert_eq!(
                std::fs::metadata(join_dir.join(file)).unwrap().mode() & 0o777,
                0o600,
                "{file} was not owner-only"
            );
        }
        std::fs::remove_dir_all(root_dir).unwrap();
        std::fs::remove_dir_all(join_dir).unwrap();
    }

    #[test]
    fn formatted_secrets_and_errors_never_reveal_key_or_token_material() {
        let now = 50_000_000;
        let dir = temp_dir("redaction");
        let initialized = RootAuthority::init(&dir, "founder", now, 100_000).unwrap();
        let root_key_hex = hex_encode(&initialized.authority.pkcs8);
        let root_key_decimal = format!("{:?}", initialized.authority.pkcs8);
        let device_key_hex = hex_encode(&initialized.device.pkcs8);
        let device_key_decimal = format!("{:?}", initialized.device.pkcs8);
        let initialized_debug = format!("{initialized:?}");
        let mut authority = initialized.authority;
        let token = authority
            .create_invite(now, 50_000, vec!["secret-peer".into()])
            .unwrap();
        let token_text = token.expose_secret().to_string();
        let backup = authority.export_root("secret passphrase").unwrap();
        let backup_text = backup.expose_secret().to_string();
        let join_dir = temp_dir("redaction-join");
        let joined = join_local(&join_dir, token.expose_secret(), "joiner", now).unwrap();
        let joined_debug = format!("{joined:?}");

        let formatted = [
            format!("{:?} {}", authority, authority),
            format!("{:?} {}", initialized.device, initialized.device),
            format!("{:?} {}", initialized.credential, initialized.credential),
            format!("{:?} {}", token, token),
            format!("{:?} {}", backup, backup),
            format!(
                "{:?} {}",
                VerifyError::BadSignature,
                VerifyError::BadSignature
            ),
            format!(
                "{:?} {}",
                IdentityError::InvalidPassphrase,
                IdentityError::InvalidPassphrase
            ),
            initialized_debug,
            joined_debug,
        ]
        .join("\n");
        for secret in [
            root_key_hex,
            root_key_decimal,
            device_key_hex,
            device_key_decimal,
            token_text,
            backup_text,
        ] {
            assert!(
                !formatted.contains(&secret),
                "formatted output exposed secret material"
            );
        }
        assert!(!formatted.contains("secret-peer"));
        assert!(!formatted.contains("secret passphrase"));
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(join_dir).unwrap();
    }

    #[test]
    fn device_key_is_rustls_compatible_and_credential_spki_is_identical() {
        let now = 60_000_000;
        let dir = temp_dir("rustls-key");
        let initialized = RootAuthority::init(&dir, "founder", now, 100_000).unwrap();
        let loaded = DeviceIdentity::load(&dir).unwrap();
        let signing_key = loaded.rustls_signing_key().unwrap();
        let rustls_spki = signing_key.public_key().expect("Ed25519 SPKI");
        assert_eq!(rustls_spki.as_ref(), loaded.spki());
        let (_, statement) = parse_member_bundle(initialized.credential.as_bytes()).unwrap();
        let payload = parse_member(&statement.payload).unwrap();
        assert_eq!(payload.device_spki, rustls_spki.as_ref());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn malformed_or_truncated_invite_is_rejected_without_echoing_it() {
        let now = 70_000_000;
        let malformed_dir = temp_dir("malformed-invite");
        let malformed = "pi-mesh-invite-v1.deadbeef-secret-marker";
        let error = match join_local(&malformed_dir, malformed, "joiner", now) {
            Ok(_) => panic!("malformed invite was accepted"),
            Err(error) => error,
        };
        assert_eq!(error, IdentityError::Malformed);
        assert!(!format!("{error:?} {error}").contains(malformed));
        assert!(!malformed_dir.exists());

        let root_dir = temp_dir("truncated-invite-root");
        let initialized = RootAuthority::init(&root_dir, "founder", now, 100_000).unwrap();
        let mut authority = initialized.authority;
        let token = authority.create_invite(now, 50_000, Vec::new()).unwrap();
        let token_text = token.expose_secret();
        let truncated = &token_text[..token_text.len() - 2];
        let truncated_dir = temp_dir("truncated-invite");
        let error = match join_local(&truncated_dir, truncated, "joiner", now) {
            Ok(_) => panic!("truncated invite was accepted"),
            Err(error) => error,
        };
        assert_eq!(error, IdentityError::Malformed);
        assert!(!format!("{error:?} {error}").contains(truncated));
        assert!(!truncated_dir.exists());
        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[test]
    fn spki_fingerprint_is_sha256_hex_of_the_der_spki() {
        let mut spki = ED25519_SPKI_PREFIX.to_vec();
        spki.extend_from_slice(&[0u8; 32]);
        assert_eq!(
            fingerprint(&spki),
            "722abd12e99a5367f375aeb9672a8e07712e03c2add16fa8d6914d1cfa2efe0c"
        );
    }

    #[test]
    fn load_mesh_distinguishes_absent_ready_and_corrupt_without_reinit() {
        let now = 1_000_000;
        let empty = temp_dir("load-absent");
        assert!(matches!(load_mesh(&empty), MeshIdentity::Absent));

        let root_dir = temp_dir("load-root");
        let initialized = RootAuthority::init(&root_dir, "founder", now, 86_400_000).unwrap();
        let MeshIdentity::Ready(loaded) = load_mesh(&root_dir) else {
            panic!("root identity was not ready");
        };
        assert_eq!(loaded.name, "founder");
        assert_eq!(loaded.kind, CredentialKind::Member);
        assert_eq!(loaded.device.spki(), initialized.device.spki());
        assert_eq!(loaded.root_spki, initialized.authority.root_spki());
        assert!(loaded.root.is_some());
        assert_eq!(
            fingerprint(&loaded.root_spki),
            fingerprint(initialized.authority.root_spki())
        );

        std::fs::remove_file(root_dir.join(MEMBERSHIP_FILE)).unwrap();
        assert!(matches!(load_mesh(&root_dir), MeshIdentity::Corrupt(_)));
        assert!(root_dir.join(DEVICE_KEY_FILE).exists());
        assert!(matches!(load_mesh(&root_dir), MeshIdentity::Corrupt(_)));

        let join_dir = temp_dir("load-join");
        let mut authority = initialized.authority;
        let token = authority.create_invite(now, 60_000, Vec::new()).unwrap();
        let joined = join_local(&join_dir, token.expose_secret(), "joiner", now).unwrap();
        let MeshIdentity::Ready(member) = load_mesh(&join_dir) else {
            panic!("joined identity was not ready");
        };
        assert_eq!(member.name, "joiner");
        assert_eq!(member.kind, CredentialKind::First);
        assert!(member.root.is_none());
        assert_eq!(member.root_spki, joined.root_spki);
        std::fs::remove_dir_all(empty).ok();
        std::fs::remove_dir_all(root_dir).ok();
        std::fs::remove_dir_all(join_dir).ok();
    }

    #[test]
    fn load_mesh_is_corrupt_when_membership_spki_does_not_match_device() {
        let now = 1_000_000;
        let a = temp_dir("mismatch-a");
        let b = temp_dir("mismatch-b");
        RootAuthority::init(&a, "a", now, 86_400_000).unwrap();
        RootAuthority::init(&b, "b", now, 86_400_000).unwrap();
        std::fs::copy(b.join(MEMBERSHIP_FILE), a.join(MEMBERSHIP_FILE)).unwrap();
        assert!(matches!(load_mesh(&a), MeshIdentity::Corrupt(_)));
        std::fs::remove_dir_all(a).ok();
        std::fs::remove_dir_all(b).ok();
    }

    #[test]
    fn install_own_member_refuses_first_and_equal_or_older_not_after() {
        let now = 10_000_000;
        let root_dir = temp_dir("install-root");
        let join_dir = temp_dir("install-join");
        let mut initialized = RootAuthority::init(&root_dir, "founder", now, 86_400_000).unwrap();
        let invite = initialized
            .authority
            .create_invite(now, 50_000, Vec::new())
            .unwrap();
        let joined = join_local(&join_dir, invite.expose_secret(), "joiner", now).unwrap();
        let first = joined.credential.as_bytes().to_vec();
        let mut authority = initialized.authority;
        let member = authority
            .admit_first(&first, joined.device.spki(), now, 100_000)
            .unwrap();
        let root_spki = authority.root_spki().to_vec();
        let device = joined.device.spki().to_vec();
        assert!(install_own_member(&join_dir, &root_spki, &device, &first, now, 0).is_err());
        let (bytes, not_after) =
            install_own_member(&join_dir, &root_spki, &device, member.as_bytes(), now, 0).unwrap();
        assert_eq!(not_after, now + 100_000);
        assert!(install_own_member(
            &join_dir,
            &root_spki,
            &device,
            member.as_bytes(),
            now,
            not_after
        )
        .is_err());
        let _ = bytes;
        std::fs::remove_dir_all(root_dir).ok();
        std::fs::remove_dir_all(join_dir).ok();
    }

    #[test]
    fn demote_root_preserves_member_identity_and_rejects_non_root() {
        let now = 20_000_000;
        let root_dir = temp_dir("demote-root");
        let initialized = RootAuthority::init(&root_dir, "founder", now, 86_400_000).unwrap();
        let root_spki = initialized.authority.root_spki().to_vec();
        let device_spki = initialized.device.spki().to_vec();

        demote_root(&root_dir, now + 1000, 86_400_000).unwrap();

        let MeshIdentity::Ready(loaded) = load_mesh(&root_dir) else {
            panic!("demoted identity was not ready");
        };
        assert!(loaded.root.is_none());
        assert_eq!(loaded.root_spki, root_spki);
        assert_eq!(loaded.device.spki(), device_spki.as_slice());
        assert_eq!(loaded.kind, CredentialKind::Member);
        assert_eq!(loaded.name, "founder");
        assert!(!root_dir.join(ROOT_KEY_FILE).exists());
        assert!(!root_dir.join(REGISTRY_FILE).exists());
        assert!(root_dir.join(TRUST_FILE).exists());

        assert_eq!(
            demote_root(&root_dir, now + 2000, 86_400_000).unwrap_err(),
            IdentityError::NotRoot
        );

        std::fs::remove_dir_all(root_dir).ok();
    }

    #[test]
    fn a_root_device_statement_is_read_only_as_the_root_of_the_mesh_signed_it() {
        const DAY: u64 = 86_400_000;
        let now = 100 * DAY;
        let [dir, other_dir] = ["root-device", "root-device-other"].map(temp_dir);
        let init = |dir: &Path| RootAuthority::init(dir, "alpha", now, DAY).unwrap();
        let (root, other) = (init(&dir).authority, init(&other_dir).authority);
        let device = DeviceIdentity::generate().unwrap();
        let signed = root.sign_root_device(device.spki(), now, 7 * DAY).unwrap();
        let read = |bytes: &[u8], at: u64| verify_root_device(root.root_spki(), bytes, at);

        let stated = read(&signed, now).unwrap();
        assert_eq!(stated.device_fp, fingerprint(device.spki()));
        assert_eq!((stated.issued_at, stated.not_after), (now, now + 7 * DAY));
        assert!(!stated.renewal_due(now + 3 * DAY) && stated.renewal_due(now + 4 * DAY));

        // As with a credential, clocks may differ by the usual allowance.
        assert!(read(&signed, now - SKEW_MS).is_ok());
        assert_eq!(read(&signed, now - SKEW_MS - 1), Err(VerifyError::NotYetValid));
        assert!(read(&signed, now + 7 * DAY + SKEW_MS - 1).is_ok());
        assert_eq!(read(&signed, now + 7 * DAY + SKEW_MS), Err(VerifyError::Expired));

        let foreign = other.sign_root_device(device.spki(), now, DAY).unwrap();
        assert_eq!(read(&foreign, now), Err(VerifyError::BadSignature));
        // Signed with this root's key, and for another mesh.
        let key = Ed25519KeyPair::from_pkcs8(&root.pkcs8).unwrap();
        let mut payload = parse_statement(&signed).unwrap().payload;
        payload[1..33].copy_from_slice(&mesh_id(other.root_spki()));
        let elsewhere = sign_statement(&key, ROOT_DEVICE_DOMAIN, payload).unwrap();
        assert_eq!(read(&encode_statement(&elsewhere), now), Err(VerifyError::WrongMesh));
        // Signed by the root as something else.
        let payload = parse_statement(&signed).unwrap().payload;
        let credential = sign_statement(&key, MEMBER_DOMAIN, payload).unwrap();
        assert_eq!(read(&encode_statement(&credential), now), Err(VerifyError::BadSignature));
        for end in 0..signed.len() {
            assert!(read(&signed[..end], now).is_err(), "cut at {end}");
        }
        assert_eq!(read(&[signed.as_slice(), &[0]].concat(), now), Err(VerifyError::Malformed));
        for dir in [dir, other_dir] {
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[test]
    fn install_transferred_root_preserves_registry_and_rejects_invalid_states() {
        let now = 30_000_000;
        let root_dir = temp_dir("xfer-root");
        let member_dir = temp_dir("xfer-member");
        let other_dir = temp_dir("xfer-other");
        let empty_dir = temp_dir("xfer-empty");

        let mut initialized = RootAuthority::init(&root_dir, "alpha", now, 86_400_000).unwrap();
        let used_invite = initialized
            .authority
            .create_invite(now, 60_000, Vec::new())
            .unwrap();
        let joined = join_local(&member_dir, used_invite.expose_secret(), "beta", now).unwrap();
        let beta_cred = initialized
            .authority
            .admit_first(
                joined.credential.as_bytes(),
                joined.device.spki(),
                now,
                86_400_000,
            )
            .unwrap();
        install_own_member(
            &member_dir,
            &joined.root_spki,
            joined.device.spki(),
            beta_cred.as_bytes(),
            now,
            0,
        )
        .unwrap();

        let revoked_invite = initialized
            .authority
            .create_invite(now, 60_000, Vec::new())
            .unwrap();
        let revoked_dir = temp_dir("xfer-revoked");
        let revoked_joined =
            join_local(&revoked_dir, revoked_invite.expose_secret(), "gamma", now).unwrap();
        initialized
            .authority
            .admit_first(
                revoked_joined.credential.as_bytes(),
                revoked_joined.device.spki(),
                now,
                86_400_000,
            )
            .unwrap();
        initialized
            .authority
            .revoke(revoked_joined.device.spki())
            .unwrap();

        let (root_pkcs8, registry_json) = initialized.authority.export_root_raw().unwrap();

        // Absent mesh is rejected.
        assert_eq!(
            install_transferred_root(&empty_dir, &root_pkcs8, &registry_json, now, 86_400_000)
                .err(),
            Some(IdentityError::NotInitialized)
        );

        // Already-root is rejected.
        assert_eq!(
            install_transferred_root(&root_dir, &root_pkcs8, &registry_json, now, 86_400_000).err(),
            Some(IdentityError::AlreadyInitialized)
        );

        // Wrong mesh is rejected.
        RootAuthority::init(&other_dir, "other", now, 86_400_000).unwrap();
        let other_member_dir = temp_dir("xfer-other-member");
        let other_init = RootAuthority::load(&other_dir).unwrap();
        let mut other_auth = other_init;
        let other_invite = other_auth.create_invite(now, 60_000, Vec::new()).unwrap();
        join_local(
            &other_member_dir,
            other_invite.expose_secret(),
            "other-m",
            now,
        )
        .unwrap();
        assert_eq!(
            install_transferred_root(
                &other_member_dir,
                &root_pkcs8,
                &registry_json,
                now,
                86_400_000
            )
            .err(),
            Some(IdentityError::WrongMesh)
        );

        // Happy path: install onto beta.
        let new_auth = install_transferred_root(
            &member_dir,
            &root_pkcs8,
            &registry_json,
            now + 100,
            86_400_000,
        )
        .unwrap();
        let members = new_auth.list();
        assert_eq!(members.len(), 2);
        assert!(members.iter().any(|m| m.name == "alpha"));
        assert!(members.iter().any(|m| m.name == "beta"));
        assert!(new_auth.is_revoked(revoked_joined.device.spki()).unwrap());
        // Used invite stays rejected for another device.
        let dup_dir = temp_dir("xfer-dup");
        let dup_joined =
            join_local(&dup_dir, revoked_invite.expose_secret(), "delta", now).unwrap();
        assert_eq!(
            RootAuthority::load(&member_dir)
                .unwrap()
                .admit_first(
                    dup_joined.credential.as_bytes(),
                    dup_joined.device.spki(),
                    now + 100,
                    86_400_000
                )
                .err(),
            Some(IdentityError::InviteUsed)
        );
        let _ = std::fs::remove_dir_all(&dup_dir);

        let MeshIdentity::Ready(loaded) = load_mesh(&member_dir) else {
            panic!("transferred root was not ready");
        };
        assert!(loaded.root.is_some());
        assert_eq!(loaded.kind, CredentialKind::Member);

        std::fs::remove_dir_all(root_dir).ok();
        std::fs::remove_dir_all(member_dir).ok();
        std::fs::remove_dir_all(other_dir).ok();
        std::fs::remove_dir_all(other_member_dir).ok();
        std::fs::remove_dir_all(revoked_dir).ok();
        std::fs::remove_dir_all(empty_dir).ok();
    }

    #[test]
    fn root_transfer_guard_blocks_registry_writes_and_concurrent_transfers() {
        let now = 1_000_000;
        let root_dir = temp_dir("xfer-guard-root");
        let member_dir = temp_dir("xfer-guard-member");
        let mut initialized = RootAuthority::init(&root_dir, "alpha", now, 86_400_000).unwrap();
        let invite = initialized
            .authority
            .create_invite(now, 60_000, Vec::new())
            .unwrap();
        let joined = join_local(&member_dir, invite.expose_secret(), "beta", now).unwrap();
        initialized
            .authority
            .admit_first(
                joined.credential.as_bytes(),
                joined.device.spki(),
                now,
                86_400_000,
            )
            .unwrap();

        let guard = begin_root_transfer(&root_dir).unwrap();
        assert_eq!(
            begin_root_transfer(&root_dir).err(),
            Some(IdentityError::TransferInProgress)
        );
        assert_eq!(
            initialized.authority.revoke(joined.device.spki()).err(),
            Some(IdentityError::TransferInProgress)
        );
        assert_eq!(
            initialized
                .authority
                .create_invite(now, 60_000, Vec::new())
                .err(),
            Some(IdentityError::TransferInProgress)
        );
        drop(guard);

        assert!(initialized.authority.revoke(joined.device.spki()).is_ok());
        std::fs::remove_dir_all(root_dir).ok();
        std::fs::remove_dir_all(member_dir).ok();
    }

    #[test]
    fn concurrent_create_invite_after_cancelled_transfer_has_no_false_busy() {
        let now = 1_000_000;
        let root_dir = temp_dir("xfer-concurrent-invites");
        RootAuthority::init(&root_dir, "alpha", now, 86_400_000).unwrap();
        // Simulate a previously cancelled/completed transfer leaving the lock file behind.
        drop(begin_root_transfer(&root_dir).unwrap());

        for _ in 0..4 {
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(16));
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    let dir = root_dir.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        let mut auth = RootAuthority::load(&dir).unwrap();
                        barrier.wait();
                        auth.create_invite(now, 60_000, Vec::new())
                    })
                })
                .collect();
            for h in handles {
                let res = h.join().unwrap();
                assert!(
                    res.is_ok(),
                    "concurrent create_invite reported false busy: {res:?}"
                );
            }
        }
        std::fs::remove_dir_all(root_dir).ok();
    }
}
