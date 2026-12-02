//! The explicitly unencrypted webhook protocol. Neither a device envelope nor
//! a device-source proof can be parsed as an endpoint document.
pub(crate) mod ingress;

use super::{
    manifest::{self, Invalid},
    submission::message_id,
};
use crate::intercom::{
    mesh::{
        handshake::base64_encode,
        identity::{self, DeviceIdentity},
    },
    prekey::{CLOCK_SKEW_MS, QUEUE_TTL_MS},
};
use serde::{Deserialize, Serialize};

pub(crate) const VERSION: u8 = 1;
pub(crate) const LAST_HOP: &str = "unencrypted";
pub(crate) const MAX_BODY: usize = 64 * 1024;
const SEND: &[u8] = b"pi-famulus/relay/plaintext-endpoint/v1\0";
const RESULT: &[u8] = b"pi-famulus/relay/plaintext-endpoint-result/v1\0";

pub(crate) fn valid_id(id: &str) -> bool {
    id.strip_prefix("webhook/").is_some_and(|name| {
        !name.is_empty()
            && name.len() <= 128
            && !name.chars().any(|c| c == '@' || c == '/' || c.is_control())
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Address {
    pub id: String,
    pub owner: String,
    pub generation: uuid::Uuid,
}

impl Address {
    pub(crate) fn valid(&self) -> bool {
        valid_id(&self.id) && manifest::fingerprint(&self.owner) && !self.generation.is_nil()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Advertisement {
    pub address: Address,
    pub machine: String,
    pub expires_at_ms: u64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Submission {
    pub v: u8,
    pub plaintext: bool,
    pub body: String,
    pub member: String,
    pub authorization: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Route {
    pub endpoint: Address,
    pub message_id: String,
    pub from: Option<String>,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Authorization {
    root: String,
    origin: String,
    credential: [u8; 32],
    route: Route,
    body: [u8; 32],
}

// Only signature verification can mint Store admission. Kept separate from
// the public submission and from the device Store's NewMessage.
pub(crate) struct Verified {
    submission: Submission,
    auth: Authorization,
    member: manifest::Member,
}

impl Submission {
    pub(crate) fn sign(
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
        route: Route,
        body: String,
    ) -> Result<Self, Invalid> {
        if body.len() > MAX_BODY {
            return Err(Invalid);
        }
        let auth = Authorization {
            root: identity::fingerprint(root),
            origin: identity::fingerprint(device.spki()),
            credential: manifest::digest(credential),
            route,
            body: manifest::digest(body.as_bytes()),
        };
        Ok(Self {
            v: VERSION,
            plaintext: true,
            body,
            member: base64_encode(credential),
            authorization: base64_encode(&manifest::sign(SEND, &auth, device)?),
        })
    }

    pub(crate) fn verify(self, root: &[u8], now: u64) -> Result<Verified, Invalid> {
        if self.v != VERSION
            || !self.plaintext
            || self.body.len() > MAX_BODY
            || self.authorization.len() > 16 * 1024
        {
            return Err(Invalid);
        }
        let member = manifest::member(root, manifest::strict_base64(&self.member)?, now)?;
        let auth: Authorization = manifest::open(
            SEND,
            &manifest::strict_base64(&self.authorization)?,
            &member.spki,
        )?;
        let r = &auth.route;
        if auth.root != identity::fingerprint(root)
            || auth.origin != identity::fingerprint(&member.spki)
            || auth.credential != manifest::digest(&member.evidence.signed_bytes)
            || auth.body != manifest::digest(self.body.as_bytes())
            || !r.endpoint.valid()
            || !message_id(&r.message_id)
            || r.from
                .as_deref()
                .is_some_and(|id| !crate::intercom::device_session_id(id) || id.len() > 4096)
            || r.expires_at_ms <= now.max(r.created_at_ms)
            || r.expires_at_ms > r.created_at_ms.saturating_add(QUEUE_TTL_MS)
            || r.expires_at_ms > member.evidence.not_after_ms
            || r.created_at_ms > now.saturating_add(CLOCK_SKEW_MS)
            || r.created_at_ms < member.evidence.not_before_ms.saturating_sub(CLOCK_SKEW_MS)
        {
            return Err(Invalid);
        }
        Ok(Verified {
            submission: self,
            auth,
            member,
        })
    }
}

impl Verified {
    pub(crate) fn tenant(&self) -> &str {
        &self.auth.root
    }
    pub(crate) fn origin(&self) -> &str {
        &self.auth.origin
    }
    pub(crate) fn member(&self) -> &manifest::Member {
        &self.member
    }
    pub(crate) fn route(&self) -> &Route {
        &self.auth.route
    }
    pub(crate) fn submission(&self) -> &Submission {
        &self.submission
    }

    pub(crate) fn binding(&self) -> Binding {
        // Compact canonical authorization includes the body digest, exact
        // endpoint generation, creation/expiry and all sender semantics.
        Binding {
            root: self.tenant().into(),
            endpoint: self.route().endpoint.clone(),
            origin: self.origin().into(),
            message_id: self.route().message_id.clone(),
            commitment: manifest::digest(self.submission.authorization.as_bytes()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    pub root: String,
    pub endpoint: Address,
    pub origin: String,
    pub message_id: String,
    pub commitment: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Delivered,
    Dropped,
}

impl Status {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::Dropped => "dropped",
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    pub member: String,
    pub proof: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ResultDocument {
    binding: Binding,
    status: Status,
    credential: [u8; 32],
}

impl Receipt {
    pub(crate) fn sign(
        binding: Binding,
        status: Status,
        device: &DeviceIdentity,
        member: &[u8],
    ) -> Result<Self, Invalid> {
        if binding.endpoint.owner != identity::fingerprint(device.spki()) {
            return Err(Invalid);
        }
        Ok(Self {
            member: base64_encode(member),
            proof: base64_encode(&manifest::sign(
                RESULT,
                &ResultDocument {
                    binding,
                    status,
                    credential: manifest::digest(member),
                },
                device,
            )?),
        })
    }

    pub(crate) fn verify(
        &self,
        binding: &Binding,
        root: &[u8],
        now: u64,
    ) -> Result<(Status, manifest::Member), Invalid> {
        if self.proof.len() > 8 * 1024 {
            return Err(Invalid);
        }
        let member = manifest::member(root, manifest::strict_base64(&self.member)?, now)?;
        let doc: ResultDocument =
            manifest::open(RESULT, &manifest::strict_base64(&self.proof)?, &member.spki)?;
        if doc.binding != *binding
            || binding.root != identity::fingerprint(root)
            || binding.endpoint.owner != identity::fingerprint(&member.spki)
            || doc.credential != manifest::digest(&member.evidence.signed_bytes)
        {
            return Err(Invalid);
        }
        Ok((doc.status, member))
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Claim {
    pub origin: String,
    pub message_id: String,
    pub nonce: uuid::Uuid,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Item {
    pub dispatch_deadline_ms: u64,
    pub claim: Claim,
    pub submission: Submission,
}
