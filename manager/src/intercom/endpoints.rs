//! Local endpoint allowlist; no relay assertion reaches the POST or ingress
//! adapter without a matching configuration owned by this manager.
use super::{
    config::{Config, Endpoint},
    str_field, Runtime,
};
use crate::relay::{
    endpoint::{self, Address, LAST_HOP},
    manifest::{self, Invalid, Row},
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) fn local<'a>(cfg: &'a Config, id: &str) -> Option<&'a Endpoint> {
    let name = id.strip_prefix("webhook/")?;
    if !endpoint::valid_id(id) {
        return None;
    }
    let mut matches = cfg.endpoints.iter().filter(|ep| ep.name == name);
    let ep = matches.next()?;
    (matches.next().is_none() && super::config::webhook_url_allowed(&ep.url, &ep.secret).is_ok())
        .then_some(ep)
}

pub(super) fn addresses(rt: &Runtime, spki: &[u8]) -> Result<Vec<Address>, Invalid> {
    let mut configs = BTreeMap::new();
    for ep in &rt.cfg.endpoints {
        let id = format!("webhook/{}", ep.name);
        if local(&rt.cfg, &id).is_some() {
            configs.insert(id, serde_json::to_vec(ep).map_err(|_| Invalid)?);
        }
    }
    let owner = super::mesh::identity::fingerprint(spki);
    rt.with_ingress(|db| db.endpoint_generations(&owner, configs))
        .map_err(|_| Invalid)?
        .map_err(|_| Invalid)
}

pub(super) fn relay_addresses(rt: &Runtime, spki: &[u8]) -> Result<Vec<Address>, Invalid> {
    Ok(addresses(rt, spki)?
        .into_iter()
        .filter(|address| {
            local(&rt.cfg, &address.id).is_some_and(|endpoint| endpoint.relay_plaintext)
        })
        .collect())
}

pub(super) fn rows(rt: &Runtime, spki: &[u8], machine: &str) -> Result<Vec<Row>, Invalid> {
    Ok(addresses(rt, spki)?
        .into_iter()
        .map(|a| manifest::endpoint_row(a, machine))
        .collect())
}

pub(super) fn relay_rows(rt: &Runtime, spki: &[u8], machine: &str) -> Result<Vec<Row>, Invalid> {
    Ok(relay_addresses(rt, spki)?
        .into_iter()
        .map(|a| manifest::endpoint_row(a, machine))
        .collect())
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum Ingress {
    Local(LocalIngress),
    Hosted(HostedIngress),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LocalIngress {
    endpoint: String,
    secret: String,
    to: String,
    body: String,
    recipient_device: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HostedIngress {
    signed: endpoint::ingress::Signed,
}

impl Runtime {
    // Only the owner-local socket is wired to this interface. The exact
    // configured endpoint and nonempty secret authorize the operation, never
    // a caller-selected from/as/reply_to. No device proof is emitted.
    pub(super) async fn endpoint_ingress(&self, request: Ingress) -> Result<Value, String> {
        let refused = "endpoint ingress refused";
        if *self.closing.borrow() {
            return Err(refused.into());
        }
        let now = self.clock.now_ms();
        let (id, from, scope, to, body, expiry) = match request {
            Ingress::Local(request) => {
                use ring::hmac;
                let ep = local(&self.cfg, &request.endpoint).ok_or(refused)?;
                let check =
                    hmac::Key::new(hmac::HMAC_SHA256, b"pi-famulus/local-endpoint-ingress/v1");
                let configured = hmac::sign(&check, ep.secret.as_bytes());
                if ep.secret.is_empty()
                    || request.secret.len() > 4096
                    || hmac::verify(&check, request.secret.as_bytes(), configured.as_ref()).is_err()
                    || !super::device_session_id(&request.to)
                    || request.body.len() > endpoint::MAX_BODY
                {
                    return Err(refused.into());
                }
                if let Some(device) = request.recipient_device {
                    let signed = super::relay_link::authorize_ingress(
                        self,
                        device,
                        request.to,
                        &request.endpoint,
                        request.body,
                    )
                    .map_err(|_| refused)?;
                    return Ok(json!({"signed":signed,"last_hop":LAST_HOP}));
                }
                let mesh = self.cfg.state_dir.join("mesh");
                if !mesh.is_dir() {
                    let mut builder = std::fs::DirBuilder::new();
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::DirBuilderExt;
                        builder.mode(0o700);
                    }
                    builder.recursive(true).create(mesh).map_err(|_| refused)?;
                }
                let from = format!("{}@{}", request.endpoint, self.machine);
                (
                    uuid::Uuid::new_v4().to_string(),
                    from,
                    request.endpoint,
                    request.to,
                    request.body,
                    now.saturating_add(endpoint::ingress::LIFETIME_MS),
                )
            }
            Ingress::Hosted(request) => {
                let (route, machine) = super::relay_link::verify_ingress(self, &request.signed)
                    .map_err(|_| refused)?;
                let from = format!("{}@{machine}", route.endpoint.id);
                let id = format!("endpoint-{}-{}", route.endpoint.owner, route.message_id);
                (
                    id,
                    from,
                    route.endpoint.owner,
                    route.target,
                    request.signed.body,
                    route.expiry,
                )
            }
        };
        let Some(target) = self
            .directory_with_routes()
            .await
            .0
            .into_iter()
            .find(|row| self.local_agent(row) && str_field(row, "id") == to)
        else {
            return Err("endpoint ingress requires an exact local device session".into());
        };
        if !self
            .with_ingress(|db| db.reserve_endpoint_ingress(&id, &scope, &to, expiry, now))
            .map_err(|_| refused)?
            .map_err(|_| refused)?
        {
            return Err(refused.into());
        }
        let frame = json!({"type":"deliver","session_id":to,"message_id":id,
            "from":from,"body":body,"unverified_source":true});
        {
            let mut state = self.state.lock().unwrap();
            state.prune_deliveries(now);
            state.admit(&id, "", &to, false, now)?;
            if let Some(d) = state.messages.get_mut(&id) {
                d.origin_endpoint = Some(json!({"id":from, "unverified_source":true}));
            }
        }
        let result = self
            .inject_local(&target, frame, "prompting", false, None)
            .await;
        let mut response = json!({"message_id":id,"unverified_source":true,"last_hop":LAST_HOP});
        match result {
            Ok(status) => {
                self.initial_status(&id, &status);
                response["status"] = json!(status);
            }
            Err(error) => {
                let status = if error.contains("outcome unknown") {
                    "unknown"
                } else {
                    "dropped"
                };
                self.record_status(&id, status, false);
                response["status"] = json!(status);
                response["error"] = json!(error);
            }
        }
        self.with_ingress(|db| {
            db.settle_endpoint_ingress(&id, str_field(&response, "status"), self.clock.now_ms())
        })
        .map_err(|_| refused)?
        .map_err(|_| refused)?;
        Ok(response)
    }

    pub(super) fn endpoint_message_status(&self, id: &str) -> Option<(String, u64, bool)> {
        // Don't create a mesh/ledger directory for a local-only manager.
        if !self.has_ingress_store() {
            return None;
        }
        self.with_ingress(|db| db.endpoint_projection(id))
            .ok()?
            .ok()?
    }

    pub(super) fn add_message_provenance(delivery: &super::Delivery, output: &mut Value) {
        if delivery.relay_authority {
            output["authority"] = json!("relay");
        }
        if delivery.target_endpoint.as_ref().is_some_and(|r| {
            str_field(r, "harness") == "webhook" && endpoint::valid_id(str_field(r, "id"))
        }) {
            output["last_hop"] = json!(LAST_HOP);
        }
        if delivery
            .origin_endpoint
            .as_ref()
            .is_some_and(|r| r["unverified_source"] == true)
        {
            output["unverified_source"] = json!(true);
            output["last_hop"] = json!(LAST_HOP);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        clock::Clock,
        intercom::{engine, Session},
        relay::tests::TempDir,
    };
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn uncertain_endpoint_injection_remains_unknown_for_late_read() {
        let dir = TempDir::new();
        let cfg = Config {
            state_dir: dir.0.clone(),
            endpoints: vec![Endpoint {
                name: "alerts".into(),
                url: "http://127.0.0.1:9/hook".into(),
                secret: "secret".into(),
                auth: "hmac".into(),
                relay_plaintext: false,
            }],
            ..Config::default()
        };
        let clock = Clock::manual_for_test();
        clock.resume_at(1_000_000);
        let rt = engine::transport_runtime_on(cfg, clock);
        let (tx, mut rx) = mpsc::channel(1);
        rt.state.lock().unwrap().sessions.insert(
            "pi/target".into(),
            Session {
                value: json!({"id":"pi/target","harness":"pi"}),
                owner: 1,
                epoch: 1,
                tx,
                disconnect: None,
                caps: Default::default(),
                idle_since: None,
            },
        );
        let request = Ingress::Local(LocalIngress {
            endpoint: "webhook/alerts".into(),
            secret: "secret".into(),
            to: "pi/target".into(),
            body: "body".into(),
            recipient_device: None,
        });
        let observe = async {
            let push = rx.recv().await.unwrap();
            push.written
                .unwrap()
                .send(Err("plugin write outcome unknown".into()))
                .unwrap();
        };
        let (response, ()) = tokio::join!(rt.endpoint_ingress(request), observe);
        let response = response.unwrap();
        assert_eq!(response["status"], "unknown", "{response}");
        let mid = str_field(&response, "message_id");
        assert_eq!(rt.endpoint_message_status(mid).unwrap().0, "unknown");
        rt.local_receipt(mid, "pi/target", "read").await;
        assert_eq!(rt.endpoint_message_status(mid).unwrap().0, "read");
    }
}
