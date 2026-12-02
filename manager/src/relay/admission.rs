use super::manifest::{member, strict_base64};
use super::store::MemberCredentialEvidence;
use super::wire::Hello;
use crate::intercom::mesh::identity;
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

    pub(super) fn get(&self, root: &str) -> Option<&[u8]> {
        self.0.get(root).map(Vec::as_slice)
    }

    pub(super) fn admit(
        &self,
        hello: Hello,
        tls_spki: &[u8],
        now: u64,
    ) -> Result<Principal, Unauthenticated> {
        let root = self.get(&hello.root).ok_or(Unauthenticated)?;
        let signed_bytes = strict_base64(&hello.member).map_err(|_| Unauthenticated)?;
        let member = member(root, signed_bytes, now).map_err(|_| Unauthenticated)?;
        if member.spki != tls_spki {
            return Err(Unauthenticated);
        }
        Ok(Principal {
            root: hello.root,
            device: identity::fingerprint(tls_spki),
            member: member.evidence,
        })
    }
}
