use super::*;

const DOMAIN: &[u8] = b"pi-famulus/endpoint-ingress/v1\0";
pub(crate) const LIFETIME_MS: u64 = 60_000;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Signed {
    pub body: String,
    member: String,
    authorization: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Route {
    pub endpoint: Address,
    pub recipient_device: String,
    pub target: String,
    pub message_id: String,
    pub expiry: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Document {
    root: String,
    credential: [u8; 32],
    body: [u8; 32],
    route: Route,
}

impl Signed {
    pub(crate) fn sign(
        root: &[u8],
        device: &DeviceIdentity,
        member: &[u8],
        route: Route,
        body: String,
    ) -> Result<Self, Invalid> {
        let authorization = manifest::sign(
            DOMAIN,
            &Document {
                root: identity::fingerprint(root),
                credential: manifest::digest(member),
                body: manifest::digest(body.as_bytes()),
                route,
            },
            device,
        )?;
        Ok(Self {
            body,
            member: base64_encode(member),
            authorization: base64_encode(&authorization),
        })
    }

    pub(crate) fn verify(
        &self,
        root: &[u8],
        recipient: &[u8],
        now: u64,
    ) -> Result<(Route, manifest::Member), Invalid> {
        if self.body.len() > MAX_BODY || self.authorization.len() > 16 * 1024 {
            return Err(Invalid);
        }
        let member = manifest::member(root, manifest::strict_base64(&self.member)?, now)?;
        let doc: Document = manifest::open(
            DOMAIN,
            &manifest::strict_base64(&self.authorization)?,
            &member.spki,
        )?;
        let route = doc.route;
        if doc.root != identity::fingerprint(root)
            || doc.credential != manifest::digest(&member.evidence.signed_bytes)
            || doc.body != manifest::digest(self.body.as_bytes())
            || !route.endpoint.valid()
            || route.endpoint.owner != identity::fingerprint(&member.spki)
            || route.recipient_device != identity::fingerprint(recipient)
            || !crate::intercom::device_session_id(&route.target)
            || !message_id(&route.message_id)
            || route.expiry <= now
            || route.expiry > now.saturating_add(LIFETIME_MS + CLOCK_SKEW_MS)
            || route.expiry > member.evidence.not_after_ms
        {
            return Err(Invalid);
        }
        Ok((route, member))
    }
}
