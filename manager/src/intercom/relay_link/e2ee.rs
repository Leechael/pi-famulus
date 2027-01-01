use super::{manifest, Invalid, Key, Lifetime, LinkConfig, Routing, Runtime, Verified};
use crate::{
    intercom::{
        envelope::{self, VerifiedDevice},
        mesh::identity,
        prekey::{self, PrekeyRing, SecretStateBytes},
        replay,
    },
    relay::{directory::Target, submission, wire::Deliver},
};
use serde_json::{json, Value};
use std::{fs, io::Read, path::PathBuf, sync::Mutex};
use zeroize::Zeroizing;

pub(super) struct Keys {
    path: PathBuf,
    ring: Mutex<PrekeyRing>,
}

impl Keys {
    pub(super) fn load(dir: &std::path::Path, p: &LinkConfig) -> Result<Self, Invalid> {
        let path = dir.join(format!(
            "relay-prekeys-{}-{}.bin",
            identity::fingerprint(&p.root),
            identity::fingerprint(p.device.spki())
        ));
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let ring = match options.open(&path) {
            Ok(file) => {
                let metadata = file.metadata().map_err(|_| Invalid)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if metadata.permissions().mode() & 0o077 != 0 {
                        return Err(Invalid);
                    }
                }
                const MAX_STATE: usize = 2 * 1024 * 1024;
                if !metadata.is_file() || metadata.len() > MAX_STATE as u64 {
                    return Err(Invalid);
                }
                let mut bytes = Zeroizing::new(Vec::with_capacity(metadata.len() as usize + 1));
                file.take(MAX_STATE as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| Invalid)?;
                if bytes.len() as u64 != metadata.len() {
                    return Err(Invalid);
                }
                PrekeyRing::decode_secret_state(
                    SecretStateBytes::new(std::mem::take(&mut *bytes)),
                    &p.root,
                )
                .map_err(|_| Invalid)?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => PrekeyRing::default(),
            Err(_) => return Err(Invalid),
        };
        Ok(Self {
            path,
            ring: Mutex::new(ring),
        })
    }

    fn persist(&self, ring: &PrekeyRing) -> Result<(), Invalid> {
        let secret = ring.encode_secret_state().map_err(|_| Invalid)?;
        identity::private_write(&self.path, secret.as_bytes()).map_err(|_| Invalid)
    }

    pub(super) fn observed_now(&self, now: u64) -> u64 {
        self.ring.lock().unwrap().observe_and_prune(now)
    }

    pub(super) fn publish(&self, p: &LinkConfig, now: u64) -> Result<Vec<u8>, Invalid> {
        let mut ring = self.ring.lock().unwrap();
        // A changed Member presentation rotates even if the old key remains
        // valid for queued work; the announcement must embed the exact Member.
        let announcement = ring
            .current_or_rotate(&p.device, &p.credential, &p.root, now)
            .map_err(|_| Invalid)?;
        self.persist(&ring)?;
        Ok(announcement)
    }
}

pub(super) fn local_now(rt: &Runtime) -> Result<u64, Invalid> {
    rt.with_ingress(|db| db.floor(rt.clock.now_ms()))
        .map_err(|_| Invalid)?
        .map_err(|_| Invalid)
}

fn inner_route(r: &Routing, credential_end: u64) -> Result<envelope::Routing, Invalid> {
    let inner = envelope::Routing::new(
        &r.to_session,
        r.from_session.as_deref().unwrap_or_default(),
        r.reply_to.as_deref().unwrap_or_default(),
        &r.from_mode,
        &r.message_id,
        r.created_at_ms,
        credential_end,
    )
    .map_err(|_| Invalid)?;
    if inner.expires_at_ms != r.expires_at_ms {
        return Err(Invalid);
    }
    Ok(inner)
}

pub(super) fn seal(
    p: &LinkConfig,
    target: &Target,
    r: &Routing,
    body: &str,
    now: u64,
) -> Result<envelope::EnvelopeBytes, Invalid> {
    let key = target.prekey().ok_or(Invalid)?;
    if now >= key.not_after_ms() || !target.belongs_to(&p.root) {
        return Err(Invalid);
    }
    let sender = VerifiedDevice::verify(&p.root, &p.credential, now).map_err(|_| Invalid)?;
    let inner = inner_route(r, sender.not_after_ms())?;
    // The complete sender signature commits to routing and to the encrypted
    // semantic commitment. The digest is *inside* HPKE, never a low-entropy
    // plaintext fingerprint visible to the relay. Shared ingress separately
    // keys the full immutable semantics, equally for direct and relay copies.
    let mut payload = Zeroizing::new(Vec::with_capacity(32 + body.len()));
    payload.extend_from_slice(&manifest::digest(body.as_bytes()));
    payload.extend_from_slice(body.as_bytes());
    envelope::seal(
        &p.device,
        &sender,
        prekey::device_id(target.spki()),
        key,
        now,
        inner,
        &payload,
    )
    .map_err(|_| Invalid)
}

/// Why a delivery was not opened.
#[derive(Debug)]
pub(super) enum Refusal {
    /// The message does not pass, and coming again would not help it.
    Invalid,
    /// This machine's storage failed: nothing was settled about the message.
    Local,
}

impl From<Invalid> for Refusal {
    fn from(_: Invalid) -> Self {
        Self::Invalid
    }
}

pub(super) async fn validate(
    rt: &Runtime,
    h: &super::Handle,
    keys: &Keys,
    d: &Deliver,
) -> Result<(Verified, String, Value, bool), Refusal> {
    let p = &h.config;
    // Reading the clock floor writes to the ledger.
    let now = local_now(rt).map_err(|_| Refusal::Local)?;
    let member = manifest::member(&p.root, manifest::strict_base64(&d.member)?, now)?;
    let opaque = manifest::strict_base64(&d.opaque)?;
    let (r, bytes) = submission::open(&p.root, &member, &opaque, now)?;
    let origin = identity::fingerprint(&member.spki);
    let key = Key {
        root: identity::fingerprint(&p.root),
        origin,
        id: r.message_id.clone(),
    };
    let lifetime = Lifetime {
        created_at_ms: r.created_at_ms,
        expires_at_ms: r.expires_at_ms,
    };
    let recipient = identity::fingerprint(p.device.spki());
    if d.origin_device_id != key.origin
        || r != d.routing
        || r.expected_recipient_device_id != recipient
        || !replay::valid_device_session(&r.to_session)
        || r.from_session != r.reply_to
        || [r.from_session.as_deref(), r.reply_to.as_deref()]
            .into_iter()
            .flatten()
            .any(|id| !replay::valid_device_session(id))
        || !h.directory.lock().unwrap().accepts_sender(
            &key.origin,
            &member.evidence.signed_bytes,
            now,
        )
        || !manifest::member(
            &p.root,
            member.evidence.signed_bytes.clone(),
            r.created_at_ms,
        )
        .is_ok_and(|created| created.spki == member.spki)
    {
        return Err(Refusal::Invalid);
    }
    let sender =
        VerifiedDevice::verify(&p.root, &member.evidence.signed_bytes, now).map_err(|_| Invalid)?;
    let local_id = prekey::device_id(p.device.spki());
    let authenticated = envelope::authenticate(bytes, local_id, &sender).map_err(|_| Invalid)?;
    if authenticated != inner_route(&r, sender.not_after_ms())? {
        return Err(Refusal::Invalid);
    }
    if !h
        .peer_permission(rt, &member.spki)
        .map_err(|_| Refusal::Local)?
    {
        return Err(Refusal::Invalid);
    }
    let local_origin_collision = if let Some(origin_session) = r.reply_to.as_deref() {
        rt.state.lock().unwrap().sessions.contains_key(origin_session)
            || rt.native.list().await.iter().any(|row| {
                super::str_field(row, "id") == origin_session && rt.local_agent(row)
            })
    } else {
        false
    };
    let opened = {
        let mut ring = keys.ring.lock().unwrap();
        // Clock, GC and HPKE share the trusted durable ingress floor. No
        // relay timestamp (even a signed one) is passed to observe/prune.
        let effective = ring.observe_and_prune(now);
        keys.persist(&ring).map_err(|_| Refusal::Local)?;
        let mut fault = false;
        envelope::open_with_gate(bytes, local_id, &sender, &mut ring, effective, || {
            match rt.with_ingress(|db| db.reserve_open(&key, lifetime, effective)) {
                Ok(Ok(reserved)) => reserved,
                _ => {
                    fault = true;
                    false
                }
            }
        })
        .map_err(|_| if fault { Refusal::Local } else { Refusal::Invalid })?
    };
    let (commitment, body) = opened.plaintext.split_first_chunk::<32>().ok_or(Refusal::Invalid)?;
    if *commitment != manifest::digest(body) {
        return Err(Refusal::Invalid);
    }
    let body = std::str::from_utf8(body).map_err(|_| Invalid)?;
    let verified = Verified {
        key,
        lifetime,
        path: super::PathTaken::Relay {
            scope: h.scope.clone(),
            generation: h.generation,
            recipient,
            commitment: manifest::digest(&opaque),
        },
    };
    // The HPKE buffer is erased at the end of this function. Existing JSON
    // and local adapter/socket copies are not zeroizing; none go to relay.
    Ok((
        verified,
        member.machine,
        json!({"session_id":r.to_session,"from":authenticated.from,"reply_to":authenticated.reply_to,"from_mode":authenticated.from_mode,"body":body}),
        local_origin_collision,
    ))
}
