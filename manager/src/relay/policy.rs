//! Hosted relay policy. These adapters may narrow admission and routing;
//! neither policy nor relay enrollment can grant mesh membership.
pub use super::admission::VerifiedAdmission;
pub use super::store::TenantId;
use crate::intercom::mesh::identity;
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrincipalKind {
    Device(String),
}

/// A device bound to a verified admission. Adapters may delegate to
/// `MemberAuthenticator` after applying extra checks; they cannot forge one.
///
/// ```compile_fail,E0451
/// use pi_famulus::relay::policy::{Principal, PrincipalKind};
/// let _ = Principal { tenant: "tenant".into(), root: "root".into(),
///                     kind: PrincipalKind::Device("device".into()) };
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    tenant: TenantId,
    root: String,
    kind: PrincipalKind,
}

impl Principal {
    pub fn tenant(&self) -> &str {
        &self.tenant
    }
    pub fn root(&self) -> &str {
        &self.root
    }
    pub fn kind(&self) -> &PrincipalKind {
        &self.kind
    }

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

/// An adapter could not make a decision. Deliberately contains no tenant,
/// subject, backend diagnostics, or other sensitive material.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PolicyError;

impl std::fmt::Display for PolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("relay policy unavailable")
    }
}

impl std::error::Error for PolicyError {}

fn checked<T>(result: Result<T, PolicyError>, stage: &'static str) -> Option<T> {
    use std::io::Write;
    match result {
        Ok(value) => Some(value),
        Err(_) => {
            let _ = writeln!(std::io::stderr(), "relay policy failed: {stage}");
            None
        }
    }
}

pub trait Authenticator: Send + Sync + 'static {
    /// Called only after TLS possession and root-signed Member verification.
    /// The core rejects any changed subject, root, or tenant.
    fn authenticate(
        &self,
        verified: &VerifiedAdmission,
        tenant: &str,
    ) -> Result<Option<Principal>, PolicyError>;
}

#[derive(Clone, Copy, Default)]
pub struct MemberAuthenticator;

impl Authenticator for MemberAuthenticator {
    fn authenticate(
        &self,
        verified: &VerifiedAdmission,
        tenant: &str,
    ) -> Result<Option<Principal>, PolicyError> {
        Ok(Some(Principal {
            tenant: tenant.into(),
            root: verified.root().into(),
            kind: PrincipalKind::Device(verified.device().into()),
        }))
    }
}

#[derive(Clone, Copy)]
pub struct SendMetadata<'a> {
    pub recipient_device: &'a str,
    pub target: &'a str,
    pub message_id: &'a str,
    pub plaintext_endpoint: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryKind {
    Device,
    DeviceReceipt,
    Endpoint,
    EndpointReceipt,
}

#[derive(Clone, Copy)]
pub enum Action<'a> {
    List {
        device: &'a str,
    },
    /// Disclose that device's signed directory manifest or use its fingerprint
    /// as a route for a new submission. Does not authorize delivery or receipts.
    Resolve {
        device: &'a str,
    },
    Send(SendMetadata<'a>),
    ClaimEndpointInbox,
    /// Disclose an item or receipt to the receiving device (`actor`).
    Deliver {
        /// Originating device, or `None` for a relay-generated status event.
        origin: Option<&'a str>,
        target_device: &'a str,
        /// Original routed session or endpoint, if available.
        target: Option<&'a str>,
        message_id: &'a str,
        kind: DeliveryKind,
    },
}

impl<'a> Action<'a> {
    pub fn target_device(self) -> Option<&'a str> {
        match self {
            Self::List { device } | Self::Resolve { device } => Some(device),
            Self::Send(meta) => Some(meta.recipient_device),
            Self::Deliver { target_device, .. } => Some(target_device),
            Self::ClaimEndpointInbox => None,
        }
    }
}

pub trait Authorizer: Send + Sync + 'static {
    /// Invoked only in the principal's active tenant/root namespace.
    /// A target fingerprint in an inbound submission is not proof it exists.
    fn allows(&self, actor: &Principal, action: Action<'_>) -> Result<bool, PolicyError>;

    /// A number that changes when a decision may have changed. The relay polls
    /// it, so it must be cheap, and tells watching devices soon after. Without
    /// it they learn of the change at the next directory heartbeat.
    fn generation(&self) -> u64 {
        0
    }
}

#[derive(Clone, Copy, Default)]
pub struct InNetwork;

impl Authorizer for InNetwork {
    fn allows(&self, _actor: &Principal, _action: Action<'_>) -> Result<bool, PolicyError> {
        Ok(true)
    }
}

pub trait TenantResolver: Send + Sync + 'static {
    /// Administrative enrollment lookup, keyed by an already verified root
    /// fingerprint. Missing or inactive enrollment returns `Ok(None)`. The
    /// result is never used to choose the public key for signature verification.
    fn active_tenant(&self, verified_root: &str) -> Result<Option<TenantId>, PolicyError>;
}

#[derive(Default)]
pub struct EnrolledTenants(HashMap<String, (TenantId, bool)>);

#[derive(Debug)]
pub struct InvalidEnrollment;

impl EnrolledTenants {
    /// Configure a root↔tenant assignment from public key material only.
    /// Assignments are fixed in a running standalone relay.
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

    /// Update this enrollment set before passing it to the relay. Not a live reload.
    pub fn deactivate(&mut self, root: &str) -> Result<(), InvalidEnrollment> {
        self.0.get_mut(root).ok_or(InvalidEnrollment)?.1 = false;
        Ok(())
    }
}

impl TenantResolver for EnrolledTenants {
    fn active_tenant(&self, verified_root: &str) -> Result<Option<TenantId>, PolicyError> {
        Ok(self
            .0
            .get(verified_root)
            .and_then(|(tenant, active)| active.then(|| tenant.clone())))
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

    pub(super) fn tenant_for_root(&self, root: &str) -> Option<TenantId> {
        let tenant = checked(self.tenants.active_tenant(root), "tenant lookup")??;
        valid_tenant(&tenant).then_some(tenant)
    }

    pub(super) fn admit(&self, verified: &VerifiedAdmission) -> Option<Principal> {
        let tenant = checked(self.tenants.active_tenant(verified.root()), "tenant lookup")??;
        if !valid_tenant(&tenant) {
            return None;
        }
        let actor = checked(
            self.authenticator.authenticate(verified, &tenant),
            "authentication",
        )??;
        (actor.tenant == tenant
            && actor.root == verified.root()
            && matches!(&actor.kind, PrincipalKind::Device(device) if device == verified.device()))
        .then_some(actor)
    }

    pub(super) fn active(&self, actor: &Principal) -> bool {
        checked(self.tenants.active_tenant(&actor.root), "tenant lookup")
            .flatten()
            .as_ref()
            == Some(&actor.tenant)
    }

    pub(super) fn generation(&self) -> u64 {
        self.authorizer.generation()
    }

    pub(super) fn allows(&self, actor: &Principal, action: Action<'_>) -> bool {
        checked(self.authorizer.allows(actor, action), "authorization").unwrap_or(false)
    }
}
