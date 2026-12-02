use super::store::MemberCredentialEvidence;
use super::wire::Hello;
use crate::intercom::mesh::{handshake::base64_decode, identity};
use std::collections::HashMap;

/// The Store takes this verified proof, never trust supplied by the wire.
pub(super) struct Principal {
    root: String,
    device: String,
    member: MemberCredentialEvidence,
}

impl Principal {
    pub(super) fn key(&self) -> (String, String) {
        (self.root.clone(), self.device.clone())
    }

    pub(super) fn into_store_parts(self) -> (String, String, MemberCredentialEvidence) {
        (self.root, self.device, self.member)
    }
}

pub(super) struct Roots(HashMap<String, Vec<u8>>);

#[derive(Debug)]
pub(super) struct Unauthenticated;

impl Roots {
    pub(super) fn new(keys: Vec<Vec<u8>>) -> Result<Self, Unauthenticated> {
        if keys.is_empty()
            || keys
                .iter()
                .any(|key| identity::raw_from_spki(key).is_none())
        {
            return Err(Unauthenticated);
        }
        Ok(Self(
            keys.into_iter()
                .map(|key| (identity::fingerprint(&key), key))
                .collect(),
        ))
    }

    pub(super) fn admit(
        &self,
        hello: Hello,
        tls_spki: &[u8],
        now: u64,
    ) -> Result<Principal, Unauthenticated> {
        let root = self.0.get(&hello.root).ok_or(Unauthenticated)?;
        let signed_bytes = base64_decode(&hello.member).ok_or(Unauthenticated)?;
        let member = identity::verify(root, Some(&signed_bytes), tls_spki, now)
            .map_err(|_| Unauthenticated)?;
        if member.kind != identity::CredentialKind::Member {
            return Err(Unauthenticated);
        }
        // The existing Mesh verifier accepts clock skew. Relay admission needs
        // the exact signed validity interval, without a renewal-only exception.
        let bounds = identity::verify_anywhere_with_validity(root, &signed_bytes, now)
            .map_err(|_| Unauthenticated)?;
        if now < bounds.not_before() || now >= bounds.not_after() {
            return Err(Unauthenticated);
        }
        Ok(Principal {
            root: hello.root,
            device: identity::fingerprint(&member.spki),
            member: MemberCredentialEvidence {
                not_before_ms: bounds.not_before(),
                not_after_ms: bounds.not_after(),
                signed_bytes,
            },
        })
    }
}
