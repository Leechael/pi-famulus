use super::manifest::{member, strict_base64};
use super::store::MemberCredentialEvidence;
use super::wire::Hello;
use crate::intercom::mesh::{handshake::VerifiedRelayPeer, identity};
use std::collections::HashMap;

/// A TLS raw-key proof bound to a currently valid Member under a configured
/// root. This is evidence for policy, not an extensible credential format.
///
/// ```compile_fail,E0451
/// use pi_famulus::relay::policy::VerifiedAdmission;
/// let _ = VerifiedAdmission { root: String::new(), device: String::new(), member: todo!() };
/// ```
///
/// ```
/// use pi_famulus::relay::policy::VerifiedAdmission;
///
/// fn inspect(admission: &VerifiedAdmission) -> (&str, &str) {
///     (admission.root(), admission.device())
/// }
/// ```
pub struct VerifiedAdmission {
    root: String,
    device: String,
    member: MemberCredentialEvidence,
}

impl VerifiedAdmission {
    pub fn root(&self) -> &str {
        &self.root
    }

    pub fn device(&self) -> &str {
        &self.device
    }

    pub(super) fn into_device_parts(self) -> (String, MemberCredentialEvidence) {
        (self.device, self.member)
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
        peer: &VerifiedRelayPeer,
        now: u64,
    ) -> Result<VerifiedAdmission, Unauthenticated> {
        let tls_spki = peer.spki();
        let root = self.get(&hello.root).ok_or(Unauthenticated)?;
        let signed_bytes = strict_base64(&hello.member).map_err(|_| Unauthenticated)?;
        let member = member(root, signed_bytes, now).map_err(|_| Unauthenticated)?;
        if member.spki != tls_spki {
            return Err(Unauthenticated);
        }
        Ok(VerifiedAdmission {
            root: hello.root,
            device: identity::fingerprint(tls_spki),
            member: member.evidence,
        })
    }
}
