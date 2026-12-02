use super::store::{ManifestEvidence, MemberCredentialEvidence, SessionAdvertisement};
use crate::intercom::mesh::{
    handshake::{base64_decode, base64_encode},
    identity::{self, CredentialKind, DeviceIdentity},
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

const DOMAIN: &[u8] = b"pi-famulus/relay/session-manifest/v1\0";
const MAX_ROWS: usize = 4096;
const MAX_MEMBER: usize = 16 * 1024;

#[derive(Debug)]
pub(crate) struct Invalid;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Row {
    pub id: String,
    pub name: Option<String>,
    pub harness: String,
    // Whitelist public row fields; private/local metadata has no wire slot.
    pub cwd: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    root: String,
    device: String,
    spki: String,
    credential_hash: [u8; 32],
    seq: u64,
    expires_at_ms: u64,
    rows: Vec<Row>,
    prekey_id: Option<[u8; 32]>,
}

pub(crate) struct Member {
    pub spki: Vec<u8>,
    pub machine: String,
    pub evidence: MemberCredentialEvidence,
}

pub(crate) fn member(root: &[u8], bytes: Vec<u8>, now: u64) -> Result<Member, Invalid> {
    if bytes.len() > MAX_MEMBER {
        return Err(Invalid);
    }
    let bounds = identity::verify_anywhere_with_validity(root, &bytes, now).map_err(|_| Invalid)?;
    if bounds.member().kind != CredentialKind::Member
        || now < bounds.not_before()
        || now >= bounds.not_after()
    {
        return Err(Invalid);
    }
    Ok(Member {
        spki: bounds.spki().to_vec(),
        machine: bounds.member().name.clone(),
        evidence: MemberCredentialEvidence {
            not_before_ms: bounds.not_before(),
            not_after_ms: bounds.not_after(),
            signed_bytes: bytes,
        },
    })
}

pub(crate) fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub(crate) fn strict_base64(input: &str) -> Result<Vec<u8>, Invalid> {
    base64_decode(input)
        .filter(|bytes| base64_encode(bytes) == input)
        .ok_or(Invalid)
}

// Canonical v1: domain (including NUL), compact JSON fixed-field struct
// encoding (ordered fields, decimal unsigned integers, UTF-8, no maps), then
// the raw 64-byte Ed25519 signature over domain + document. No alternate
// encodings, trailing bytes, or unsigned optional fields are accepted.
pub(crate) fn sign<T: Serialize>(
    domain: &[u8],
    doc: &T,
    key: &DeviceIdentity,
) -> Result<Vec<u8>, Invalid> {
    let mut bytes = domain.to_vec();
    serde_json::to_writer(&mut bytes, doc).map_err(|_| Invalid)?;
    let signature = key.sign(&bytes).map_err(|_| Invalid)?;
    bytes.extend_from_slice(&signature);
    Ok(bytes)
}

pub(crate) fn open<T: DeserializeOwned + Serialize>(
    domain: &[u8],
    bytes: &[u8],
    spki: &[u8],
) -> Result<T, Invalid> {
    let (transcript, signature) = bytes
        .split_at_checked(bytes.len().checked_sub(64).ok_or(Invalid)?)
        .ok_or(Invalid)?;
    let json = transcript.strip_prefix(domain).ok_or(Invalid)?;
    identity::verify_device_signature(spki, transcript, signature).map_err(|_| Invalid)?;
    let document: T = serde_json::from_slice(json).map_err(|_| Invalid)?;
    if serde_json::to_vec(&document).map_err(|_| Invalid)? != json {
        return Err(Invalid);
    }
    Ok(document)
}

pub(crate) struct Verified {
    document: Document,
    pub machine: String,
    pub spki: Vec<u8>,
    pub evidence: ManifestEvidence,
}

impl Verified {
    pub(crate) fn rows(&self) -> &[Row] {
        &self.document.rows
    }

    pub(crate) fn into_store_parts(self) -> (ManifestEvidence, Vec<SessionAdvertisement>) {
        let rows = self
            .document
            .rows
            .into_iter()
            .map(|row| SessionAdvertisement {
                id: row.id,
                name: row.name,
                harness: row.harness,
                metadata_json: match row.cwd {
                    Some(cwd) => serde_json::json!({"cwd": cwd}).to_string(),
                    None => "{}".into(),
                },
            })
            .collect();
        (self.evidence, rows)
    }
}

pub(crate) fn fingerprint(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 4096
        && !id.chars().any(|c| c == '@' || c.is_control())
        && !id.starts_with("webhook/")
        && !id.starts_with('_')
}

pub(crate) fn verify(
    root: &[u8],
    signed: Vec<u8>,
    credential: Vec<u8>,
    now: u64,
) -> Result<Verified, Invalid> {
    let member = member(root, credential, now)?;
    let doc: Document = open(DOMAIN, &signed, &member.spki)?;
    if doc.root != identity::fingerprint(root)
        || doc.device != identity::fingerprint(&member.spki)
        || strict_base64(&doc.spki)? != member.spki
        || doc.credential_hash != digest(&member.evidence.signed_bytes)
        || doc.seq == 0
        || doc.expires_at_ms <= now
        || doc.expires_at_ms > member.evidence.not_after_ms
        || doc.rows.len() > MAX_ROWS
        || !doc.rows.windows(2).all(|rows| rows[0].id < rows[1].id)
        || !doc.rows.iter().all(|row| {
            session_id(&row.id)
                && !row.harness.is_empty()
                && row.harness != "webhook"
                && row.harness.len() <= 4096
                && !row.harness.chars().any(char::is_control)
        })
    {
        return Err(Invalid);
    }
    Ok(Verified {
        evidence: ManifestEvidence {
            tenant_id: doc.root.clone(),
            owner_device_id: doc.device.clone(),
            sequence: doc.seq,
            signed_expires_at_ms: doc.expires_at_ms,
            signed_bytes: signed,
            signer_credential: member.evidence,
        },
        machine: member.machine,
        spki: member.spki,
        document: doc,
    })
}

pub(crate) struct Publisher<'a> {
    pub state: &'a Path,
    pub root: &'a [u8],
    pub device: &'a DeviceIdentity,
    pub credential: &'a [u8],
}

impl Publisher<'_> {
    pub(crate) fn publish(
        &self,
        now: u64,
        expires: u64,
        rows: Vec<Row>,
        prekey: Option<[u8; 32]>,
    ) -> Result<Vec<u8>, Invalid> {
        // Use one owner-local state directory per identity. The separate lock
        // survives atomic replacement; failed persistence never reaches sign.
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.state.join("relay-manifest.lock"))
            .map_err(|_| Invalid)?;
        lock.lock().map_err(|_| Invalid)?;
        let path = self.state.join("relay-manifest.sequence");
        let prior = match fs::read(&path) {
            Ok(bytes) => u64::from_be_bytes(bytes.try_into().map_err(|_| Invalid)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(_) => return Err(Invalid),
        };
        let seq = now.max(prior.checked_add(1).ok_or(Invalid)?);
        identity::private_write(&path, &seq.to_be_bytes()).map_err(|_| Invalid)?;
        self.sign_at(seq, expires, rows, prekey)
    }

    // Kept private: bypassing reserve/persist is permitted only by the
    // manifest module's negative fixtures, not the client publishing seam.
    fn sign_at(
        &self,
        seq: u64,
        expires: u64,
        mut rows: Vec<Row>,
        prekey_id: Option<[u8; 32]>,
    ) -> Result<Vec<u8>, Invalid> {
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        sign(
            DOMAIN,
            &Document {
                root: identity::fingerprint(self.root),
                device: identity::fingerprint(self.device.spki()),
                spki: base64_encode(self.device.spki()),
                credential_hash: digest(self.credential),
                seq,
                expires_at_ms: expires,
                rows,
                prekey_id,
            },
            self.device,
        )
    }
}

#[cfg(test)]
mod tests;
