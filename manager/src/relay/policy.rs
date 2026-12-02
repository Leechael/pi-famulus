//! Hosted relay policy. These adapters may narrow admission and routing;
//! neither policy nor relay enrollment can grant mesh membership.
pub use super::admission::VerifiedAdmission;
use super::store::TenantId;
use crate::intercom::mesh::identity;
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrincipalKind {
    Device(String),
    Endpoint(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    pub tenant: TenantId,
    pub root: String,
    pub kind: PrincipalKind,
}

pub trait Authenticator: Send + Sync + 'static {
    /// Called only after TLS possession and root-signed Member verification.
    /// The core rejects any changed subject, root, or tenant.
    fn authenticate(&self, verified: &VerifiedAdmission, tenant: &str) -> Option<Principal>;
}

#[derive(Clone, Copy, Default)]
pub struct MemberAuthenticator;

impl Authenticator for MemberAuthenticator {
    fn authenticate(&self, verified: &VerifiedAdmission, tenant: &str) -> Option<Principal> {
        Some(Principal {
            tenant: tenant.into(),
            root: verified.root().into(),
            kind: PrincipalKind::Device(verified.device().into()),
        })
    }
}

#[derive(Clone, Copy)]
pub struct SendMetadata<'a> {
    pub recipient_device: &'a str,
    pub target: &'a str,
    pub message_id: &'a str,
    pub plaintext_endpoint: bool,
}

#[derive(Clone, Copy)]
pub enum Action<'a> {
    List { device: &'a str },
    Resolve { device: &'a str },
    Send(SendMetadata<'a>),
    ClaimEndpointInbox,
}

impl<'a> Action<'a> {
    pub fn target_device(self) -> Option<&'a str> {
        match self {
            Self::List { device } | Self::Resolve { device } => Some(device),
            Self::Send(meta) => Some(meta.recipient_device),
            Self::ClaimEndpointInbox => None,
        }
    }
}

pub trait Authorizer: Send + Sync + 'static {
    /// Invoked only in the principal's active tenant/root namespace.
    /// A target is a device fingerprint, not proof that the target exists.
    fn allows(&self, actor: &Principal, action: Action<'_>) -> bool;
}

#[derive(Clone, Copy, Default)]
pub struct InNetwork;

impl Authorizer for InNetwork {
    fn allows(&self, actor: &Principal, _action: Action<'_>) -> bool {
        matches!(actor.kind, PrincipalKind::Device(_))
    }
}

pub trait TenantResolver: Send + Sync + 'static {
    /// Administrative enrollment lookup, keyed by an already verified root
    /// fingerprint. Missing or inactive enrollment returns None. The result
    /// is never used to choose the public key for signature verification.
    fn active_tenant(&self, verified_root: &str) -> Option<TenantId>;
}

#[derive(Default)]
pub struct EnrolledTenants(HashMap<String, (TenantId, bool)>);

#[derive(Debug)]
pub struct InvalidEnrollment;

impl EnrolledTenants {
    /// Configure a root↔tenant assignment from public key material only.
    /// Assignments are immutable; deactivation retains the reservation.
    pub fn enroll(&mut self, root_spki: &[u8], tenant: TenantId) -> Result<(), InvalidEnrollment> {
        let root = identity::fingerprint(root_spki);
        if identity::raw_from_spki(root_spki).is_none()
            || !valid_tenant(&tenant)
            || self.0.contains_key(&root)
            || self.0.values().any(|(id, _)| id == &tenant)
        {
            return Err(InvalidEnrollment);
        }
        self.0.insert(root, (tenant, true));
        Ok(())
    }

    pub fn deactivate(&mut self, root: &str) -> Result<(), InvalidEnrollment> {
        self.0.get_mut(root).ok_or(InvalidEnrollment)?.1 = false;
        Ok(())
    }
}

impl TenantResolver for EnrolledTenants {
    fn active_tenant(&self, verified_root: &str) -> Option<TenantId> {
        self.0
            .get(verified_root)
            .and_then(|(tenant, active)| active.then(|| tenant.clone()))
    }
}

fn valid_tenant(tenant: &str) -> bool {
    !tenant.is_empty()
        && tenant.len() <= 128
        && tenant
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub struct RelayPolicy<A = MemberAuthenticator, Z = InNetwork, T = EnrolledTenants> {
    authenticator: A,
    authorizer: Z,
    tenants: T,
}

impl<A: Authenticator, Z: Authorizer, T: TenantResolver> RelayPolicy<A, Z, T> {
    pub fn new(authenticator: A, authorizer: Z, tenants: T) -> Self {
        Self {
            authenticator,
            authorizer,
            tenants,
        }
    }

    pub(super) fn admit(&self, verified: &VerifiedAdmission) -> Option<Principal> {
        let tenant = self.tenants.active_tenant(verified.root())?;
        if !valid_tenant(&tenant) {
            return None;
        }
        let actor = self.authenticator.authenticate(verified, &tenant)?;
        (actor.tenant == tenant
            && actor.root == verified.root()
            && matches!(&actor.kind, PrincipalKind::Device(device) if device == verified.device()))
        .then_some(actor)
    }

    pub(super) fn active(&self, actor: &Principal) -> bool {
        self.tenants.active_tenant(&actor.root).as_deref() == Some(&actor.tenant)
    }

    pub(super) fn allows(&self, actor: &Principal, action: Action<'_>) -> bool {
        self.active(actor) && self.authorizer.allows(actor, action)
    }
}

impl Principal {
    pub(super) fn store_tenant(&self) -> TenantId {
        // Preserve legacy namespaces without allowing an administrative
        // reassignment/reused name to expose another root's stored rows.
        if self.tenant == self.root {
            self.root.clone()
        } else {
            format!("{}/{}", self.root, self.tenant)
        }
    }
}
