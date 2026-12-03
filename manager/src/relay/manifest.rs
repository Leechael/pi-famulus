#[cfg(any(test, feature = "test-clock"))]
use super::store::SessionAdvertisement;
use super::endpoint::{self, Address};
use super::store::{ManifestEvidence, MemberCredentialEvidence};
use crate::intercom::mesh::{
    handshake::{base64_decode, base64_encode},
    identity::{self, CredentialKind, DeviceIdentity},
};
use crate::intercom::prekey::{self, VerifiedPrekey};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

const DOMAIN: &[u8] = b"pi-famulus/relay/session-manifest/v1\0";
const MAX_ROWS: usize = 4096;
const MAX_MEMBER: usize = 16 * 1024;
pub(crate) const ENDPOINT_MANIFEST_LIFETIME_MS: u64 = 2 * prekey::CLOCK_SKEW_MS;
pub(crate) const ENDPOINT_MANIFEST_REFRESH_MARGIN_MS: u64 = prekey::CLOCK_SKEW_MS;

#[derive(Debug)]
pub(crate) struct Invalid;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Row {
    pub id: String,
    pub name: Option<String>,
    pub harness: String,
    // Whitelist public row fields; private/local metadata has no wire slot.
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plaintext: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<endpoint::Advertisement>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hpke: Option<Hpke>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hpke {
    suite: u16,
    public_key: [u8; 32],
    announcement: String,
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
    pub prekey: Option<VerifiedPrekey>,
}

impl Verified {
    pub(crate) fn rows(&self) -> &[Row] {
        &self.document.rows
    }

    #[cfg(any(test, feature = "test-clock"))]
    pub(crate) fn into_store_parts(self) -> (ManifestEvidence, Vec<SessionAdvertisement>) {
        let rows = self
            .document
            .rows
            .into_iter()
            .filter(|row| row.endpoint.is_none())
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
            match &row.endpoint {
                Some(ep) => row.plaintext == Some(true)
                    && row.harness == "webhook"
                    && row.cwd.is_none()
                    && row.name.as_deref() == row.id.strip_prefix("webhook/")
                    && ep.address.id == row.id
                    && ep.address.owner == doc.device
                    && ep.address.valid()
                    && ep.machine == member.machine
                    && now < ep.expires_at_ms
                    && ep.expires_at_ms == doc.expires_at_ms,
                None => row.plaintext.is_none()
                    && session_id(&row.id)
                    && !row.harness.is_empty()
                    && row.harness != "webhook"
                    && row.harness.len() <= 4096
                    && !row.harness.chars().any(char::is_control),
            }
        })
    {
        return Err(Invalid);
    }
    let prekey = doc
        .hpke
        .as_ref()
        .map(|hpke| {
            let announcement = strict_base64(&hpke.announcement)?;
            let key = prekey::verify_announcement(root, &announcement, now).map_err(|_| Invalid)?;
            if key.device_id() != prekey::device_id(&member.spki)
                || doc.prekey_id != Some(key.prekey_id())
                || hpke.suite != key.suite()
                || &hpke.public_key != key.public_key()
                || now >= key.not_after_ms()
                || doc.expires_at_ms > key.not_after_ms()
                || !prekey::announcement_uses(&announcement, &member.evidence.signed_bytes)
            {
                return Err(Invalid);
            }
            Ok(key)
        })
        .transpose()?;
    Ok(Verified {
        prekey,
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

pub(crate) fn endpoint_row(address: Address, machine: &str) -> Row {
    Row {
        name: address.id.strip_prefix("webhook/").map(str::to_owned),
        id: address.id.clone(),
        harness: "webhook".into(),
        cwd: None,
        plaintext: Some(true),
        endpoint: Some(endpoint::Advertisement {
            address,
            machine: machine.to_owned(),
            expires_at_ms: 0, // set and signed with the snapshot's exact expiry
        }),
    }
}

impl Publisher<'_> {
    pub(crate) fn publish_endpoints(
        &self, now: u64, rows: Vec<Row>,
    ) -> Result<Vec<u8>, Invalid> {
        let member = member(self.root, self.credential.to_vec(), now)?;
        self.sign_document(
            self.reserve(now)?,
            member.evidence.not_after_ms.min(
                now.saturating_add(ENDPOINT_MANIFEST_LIFETIME_MS),
            ),
            rows,
            None,
            None,
        )
    }

    pub(crate) fn publish_e2ee(
        &self,
        now: u64,
        rows: Vec<Row>,
        announcement: &[u8],
    ) -> Result<Vec<u8>, Invalid> {
        member(self.root, self.credential.to_vec(), now)?;
        let key = prekey::verify_announcement(self.root, announcement, now).map_err(|_| Invalid)?;
        if key.device_id() != prekey::device_id(self.device.spki())
            || now >= key.not_after_ms()
            || !prekey::announcement_uses(announcement, self.credential)
        {
            return Err(Invalid);
        }
        self.sign_document(
            self.reserve(now)?,
            key.not_after_ms(),
            rows,
            Some(key.prekey_id()),
            Some(Hpke {
                suite: key.suite(),
                public_key: *key.public_key(),
                announcement: base64_encode(announcement),
            }),
        )
    }

    #[cfg(test)]
    pub(crate) fn publish(
        &self,
        now: u64,
        expires: u64,
        rows: Vec<Row>,
        prekey: Option<[u8; 32]>,
    ) -> Result<Vec<u8>, Invalid> {
        self.sign_at(self.reserve(now)?, expires, rows, prekey)
    }

    fn reserve(&self, now: u64) -> Result<u64, Invalid> {
        // Use one owner-local state directory per identity. The separate lock
        // survives atomic replacement; failed persistence never reaches sign.
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(identity::sibling_lock_path(self.state, "relay-manifest").map_err(|_| Invalid)?)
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
        Ok(seq)
    }

    #[cfg(test)]
    fn sign_at(
        &self,
        seq: u64,
        expires: u64,
        rows: Vec<Row>,
        prekey_id: Option<[u8; 32]>,
    ) -> Result<Vec<u8>, Invalid> {
        self.sign_document(seq, expires, rows, prekey_id, None)
    }

    fn sign_document(
        &self,
        seq: u64,
        expires: u64,
        mut rows: Vec<Row>,
        prekey_id: Option<[u8; 32]>,
        hpke: Option<Hpke>,
    ) -> Result<Vec<u8>, Invalid> {
        for row in &mut rows {
            if let Some(endpoint) = &mut row.endpoint {
                endpoint.expires_at_ms = expires;
            }
        }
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
                hpke,
            },
            self.device,
        )
    }
}

#[cfg(test)]
mod tests;
