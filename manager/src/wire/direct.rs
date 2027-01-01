//! Direct frames. The daemon keeps working on the JSON values of version 1;
//! these turn one into a protobuf frame and back.

use super::{base64, frame, pb, status_code, status_name, unbase64, Invalid, Reader};
use crate::intercom::mesh::identity::{hex_decode, hex_encode};
use pb::frame::Kind;
use serde_json::{json, Map, Value};

const OPS: [&str; 11] = [
    "status",
    "workspace_list",
    "workspace_create",
    "workspace_close",
    "session_create",
    "session_close",
    "agent_prompt",
    "agent_keys",
    "agent_read",
    "agent_wait",
    "root_transfer",
];

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or("").to_owned()
}

fn texts(value: &Value, key: &str) -> Vec<String> {
    let items = value[key].as_array().into_iter().flatten();
    items
        .filter_map(|item| item.as_str())
        .map(str::to_owned)
        .collect()
}

/// Whether a reply holds nothing its typed message would drop.
fn only(value: &Value, keys: &[&str]) -> bool {
    value.as_object().is_some_and(|fields| {
        fields.keys().all(|key| {
            matches!(key.as_str(), "type" | "id" | "rpc_reply") || keys.contains(&key.as_str())
        })
    })
}

fn idle_kind(name: &str) -> Option<pb::IdleKind> {
    match name {
        "idle_subscribe" => Some(pb::IdleKind::Subscribe),
        "idle_cancel" => Some(pb::IdleKind::Cancel),
        "idle_notice" => Some(pb::IdleKind::Notice),
        _ => None,
    }
}

fn idle_name(kind: i32) -> Result<&'static str, Invalid> {
    match pb::IdleKind::try_from(kind) {
        Ok(pb::IdleKind::Subscribe) => Ok("idle_subscribe"),
        Ok(pb::IdleKind::Cancel) => Ok("idle_cancel"),
        Ok(pb::IdleKind::Notice) => Ok("idle_notice"),
        _ => Err(Invalid),
    }
}

/// None for a value that has no frame.
pub(crate) fn encode(value: &Value) -> Option<pb::Frame> {
    let kind = value["type"].as_str()?;
    let id = text(value, "id");
    let body = if value["rpc_reply"] == true {
        encode_reply(value, kind)?
    } else {
        encode_request(value, kind)?
    };
    Some(frame(id, body))
}

fn encode_reply(value: &Value, kind: &str) -> Option<Kind> {
    let opaque = || {
        let mut rest = value.as_object()?.clone();
        rest.remove("id");
        rest.remove("rpc_reply");
        Some(Kind::RemoteResult(pb::RemoteResult {
            response_json: serde_json::to_vec(&rest).ok()?,
        }))
    };
    match kind {
        "send" if only(value, &["message_id", "status", "last_hop"]) => {
            Some(Kind::SendAck(pb::SendAck {
                message_id: text(value, "message_id"),
                status: status_code(value["status"].as_str()?)?,
                last_hop_unencrypted: value["last_hop"] == "unencrypted",
            }))
        }
        "error" if only(value, &["code", "message"]) => Some(Kind::Error(pb::Error {
            code: text(value, "code"),
            message: text(value, "message"),
        })),
        "root_transfer_ack" => Some(Kind::RootTransferAck(pb::RootTransferAck {
            ok: value["ok"] == true,
            error: text(value, "error"),
        })),
        _ => match idle_kind(kind).filter(|_| only(value, &["subscription_id", "status"])) {
            Some(idle) => Some(Kind::IdleAck(pb::IdleAck {
                kind: idle as i32,
                subscription_id: text(value, "subscription_id"),
                status: text(value, "status"),
            })),
            None => opaque(),
        },
    }
}

fn encode_request(value: &Value, kind: &str) -> Option<Kind> {
    if let Some(idle) = idle_kind(kind) {
        return Some(Kind::Idle(pb::Idle {
            kind: idle as i32,
            subscription_id: text(value, "subscription_id"),
            machine_id: text(value, "machine_id"),
            watcher: text(value, "watcher"),
            session_id: text(value, "session_id"),
            from: text(value, "from"),
            status: text(value, "status"),
        }));
    }
    Some(match kind {
        "send" => Kind::Send(pb::Send {
            message_id: text(value, "message_id"),
            to: text(value, "to"),
            reply_to: text(value, "reply_to"),
            from_mode: text(value, "from_mode"),
            body: value["body"].as_str()?.to_owned(),
            created_at_ms: value["created_at_ms"].as_u64(),
            expires_at_ms: value["expires_at_ms"].as_u64(),
        }),
        "receipt" => Kind::Receipt(pb::Receipt {
            message_id: text(value, "message_id"),
            from: text(value, "from"),
            status: status_code(value["status"].as_str()?)?,
            drop_reason: text(value, "drop_reason"),
        }),
        "snapshot" => Kind::Directory(pb::Directory {
            revision: 1,
            base_revision: 0,
            machine_id: text(value, "machine_id"),
            upsert: value["sessions"]
                .as_array()?
                .iter()
                .filter_map(row)
                .collect(),
            remove: Vec::new(),
            endpoints: signed_endpoints(&value["endpoints"]),
        }),
        "error" => Kind::Error(pb::Error {
            code: text(value, "code"),
            message: text(value, "message"),
        }),
        "mesh_endpoints" => Kind::MeshEndpoints(pb::MeshEndpoints {
            listen_port: u32::try_from(value["listen_port"].as_u64().unwrap_or(0)).unwrap_or(0),
            addrs: texts(value, "addrs"),
            known: value["known"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|peer| pb::KnownPeer {
                    fp: text(peer, "fp"),
                    name: text(peer, "name"),
                    addrs: texts(peer, "addrs"),
                })
                .collect(),
            root_device: value["root_device"].as_str().and_then(unbase64),
        }),
        "root_transfer" => Kind::RootTransfer(pb::RootTransfer {
            root_pkcs8: hex_decode(value["root_pkcs8"].as_str()?)?,
            registry_json: serde_json::to_vec(&value["registry"]).ok()?,
        }),
        "credential" => Kind::Credential(pb::Credential {
            credential: unbase64(value["credential"].as_str()?)?,
        }),
        "presentation" => Kind::Presentation(pb::Presentation {
            presentation: unbase64(value["presentation"].as_str()?)?,
        }),
        "credential_bundle" => Kind::CredentialBundle(pb::CredentialBundle {
            credentials: texts(value, "credentials")
                .iter()
                .filter_map(|entry| unbase64(entry))
                .collect(),
        }),
        op if OPS.contains(&op) => {
            let mut rest = value.as_object()?.clone();
            rest.remove("type");
            rest.remove("id");
            Kind::RemoteOp(pb::RemoteOp {
                op: op.to_owned(),
                request_json: serde_json::to_vec(&rest).ok()?,
            })
        }
        _ => return None,
    })
}

fn signed_endpoints(value: &Value) -> Option<pb::SignedEndpoints> {
    Some(pb::SignedEndpoints {
        member: unbase64(value["member"].as_str()?)?,
        manifest: unbase64(value["manifest"].as_str()?)?,
    })
}

fn row(value: &Value) -> Option<pb::SessionRow> {
    let mut rest = value.as_object()?.clone();
    let mut take = |key: &str| match rest.get(key) {
        Some(Value::String(_)) => rest.remove(key).and_then(|v| v.as_str().map(str::to_owned)),
        _ => None,
    };
    let (id, harness, name, cwd) = (take("id"), take("harness"), take("name"), take("cwd"));
    Some(pb::SessionRow {
        id: id.unwrap_or_default(),
        harness: harness.unwrap_or_default(),
        name,
        cwd,
        extra_json: if rest.is_empty() {
            Vec::new()
        } else {
            serde_json::to_vec(&rest).ok()?
        },
    })
}

fn object(bytes: &[u8]) -> Result<Map<String, Value>, Invalid> {
    serde_json::from_slice(bytes).map_err(|_| Invalid)
}

/// The value of a row of a directory.
fn row_value(row: &pb::SessionRow) -> Result<Value, Invalid> {
    let mut fields = if row.extra_json.is_empty() {
        Map::new()
    } else {
        object(&row.extra_json)?
    };
    fields.insert("id".into(), json!(row.id));
    if !row.harness.is_empty() {
        fields.insert("harness".into(), json!(row.harness));
    }
    if let Some(name) = &row.name {
        fields.insert("name".into(), json!(name));
    }
    if let Some(cwd) = &row.cwd {
        fields.insert("cwd".into(), json!(cwd));
    }
    Ok(Value::Object(fields))
}

/// `value` with the fields that are not empty.
fn filled<const N: usize>(mut value: Value, fields: [(&str, String); N]) -> Value {
    for (key, field) in fields {
        if !field.is_empty() {
            value[key] = json!(field);
        }
    }
    value
}

/// What one connection has read so far.
#[derive(Default)]
pub(crate) struct DirectReader {
    link: Reader,
}

impl DirectReader {
    /// The value a message completes. An error closes the connection.
    pub(crate) fn read(&mut self, message: &[u8]) -> Result<Option<Value>, Invalid> {
        let Some((frame, _)) = self.link.read(message)? else {
            return Ok(None);
        };
        let id = frame.id;
        let request = |kind: &str| filled(json!({"type": kind}), [("id", id.clone())]);
        let reply = |kind: &str| json!({"type": kind, "id": id.clone(), "rpc_reply": true});
        let value = match frame.kind.ok_or(Invalid)? {
            Kind::Settings(settings) => {
                return if settings.sessions.len() > 1024 {
                    Err(Invalid)
                } else {
                    Ok(None)
                };
            }
            Kind::Send(send) => {
                if send.created_at_ms.is_some() != send.expires_at_ms.is_some() {
                    return Err(Invalid);
                }
                let mut value = filled(request("send"), [("reply_to", send.reply_to)]);
                value["message_id"] = json!(send.message_id);
                value["to"] = json!(send.to);
                value["from_mode"] = json!(send.from_mode);
                value["body"] = json!(send.body);
                if let (Some(created), Some(expires)) = (send.created_at_ms, send.expires_at_ms) {
                    value["created_at_ms"] = json!(created);
                    value["expires_at_ms"] = json!(expires);
                }
                value
            }
            Kind::SendAck(ack) => {
                let mut value = reply("send");
                value["message_id"] = json!(ack.message_id);
                value["status"] = json!(status_name(ack.status)?);
                if ack.last_hop_unencrypted {
                    value["last_hop"] = json!("unencrypted");
                }
                value
            }
            Kind::Receipt(receipt) => {
                let mut value = filled(request("receipt"), [("drop_reason", receipt.drop_reason)]);
                value["message_id"] = json!(receipt.message_id);
                value["from"] = json!(receipt.from);
                value["status"] = json!(status_name(receipt.status)?);
                value
            }
            Kind::Directory(directory) => snapshot(directory)?,
            Kind::Idle(idle) => filled(
                request(idle_name(idle.kind)?),
                [
                    ("subscription_id", idle.subscription_id),
                    ("machine_id", idle.machine_id),
                    ("watcher", idle.watcher),
                    ("session_id", idle.session_id),
                    ("from", idle.from),
                    ("status", idle.status),
                ],
            ),
            Kind::IdleAck(ack) => filled(
                reply(idle_name(ack.kind)?),
                [
                    ("subscription_id", ack.subscription_id),
                    ("status", ack.status),
                ],
            ),
            Kind::Error(error) => {
                let mut value = reply("error");
                value["code"] = json!(error.code);
                value["message"] = json!(error.message);
                value
            }
            Kind::RemoteOp(op) => {
                if !OPS.contains(&op.op.as_str()) || op.op == "root_transfer" {
                    return Err(Invalid);
                }
                let mut value = Value::Object(object(&op.request_json)?);
                value["type"] = json!(op.op);
                value["id"] = json!(id);
                // A request that says it is a reply would be taken for one.
                value.as_object_mut().ok_or(Invalid)?.remove("rpc_reply");
                value
            }
            Kind::RemoteResult(result) => {
                let mut value = Value::Object(object(&result.response_json)?);
                value["id"] = json!(id);
                value["rpc_reply"] = json!(true);
                value
            }
            Kind::MeshEndpoints(endpoints) => {
                let known: Vec<Value> = endpoints
                    .known
                    .iter()
                    .map(|peer| json!({"fp": peer.fp, "name": peer.name, "addrs": peer.addrs}))
                    .collect();
                let mut value = request("mesh_endpoints");
                value["v"] = json!(1);
                value["listen_port"] = json!(endpoints.listen_port);
                value["addrs"] = json!(endpoints.addrs);
                value["known"] = json!(known);
                if let Some(root_device) = endpoints.root_device {
                    value["root_device"] = json!(base64(&root_device));
                }
                value
            }
            Kind::RootTransfer(transfer) => {
                let mut value = request("root_transfer");
                value["v"] = json!(1);
                value["root_pkcs8"] = json!(hex_encode(&transfer.root_pkcs8));
                value["registry"] = Value::Object(object(&transfer.registry_json)?);
                value
            }
            Kind::RootTransferAck(ack) => {
                let mut value = filled(reply("root_transfer_ack"), [("error", ack.error)]);
                value["v"] = json!(1);
                value["ok"] = json!(ack.ok);
                value
            }
            Kind::Credential(credential) => {
                let mut value = request("credential");
                value["v"] = json!(1);
                value["credential"] = json!(base64(&credential.credential));
                value
            }
            Kind::Presentation(presentation) => {
                let mut value = request("presentation");
                value["v"] = json!(1);
                value["presentation"] = json!(base64(&presentation.presentation));
                value
            }
            Kind::CredentialBundle(bundle) => {
                let credentials: Vec<String> =
                    bundle.credentials.iter().map(|it| base64(it)).collect();
                let mut value = request("credential_bundle");
                value["v"] = json!(1);
                value["credentials"] = json!(credentials);
                value
            }
            Kind::Credit(_)
            | Kind::Chunk(_)
            | Kind::ChunkAbort(_)
            | Kind::RelayRequest(_)
            | Kind::RelayReply(_)
            | Kind::Push(_) => return Err(Invalid),
        };
        Ok(Some(value))
    }
}

/// The snapshot of a directory frame. Nothing sends deltas yet.
fn snapshot(directory: pb::Directory) -> Result<Value, Invalid> {
    if directory.base_revision != 0 {
        return Err(Invalid);
    }
    let sessions = directory
        .upsert
        .iter()
        .map(row_value)
        .collect::<Result<Vec<_>, _>>()?;
    let mut value =
        json!({"type":"snapshot","machine_id":directory.machine_id,"sessions":sessions});
    if let Some(endpoints) = &directory.endpoints {
        value["endpoints"] = json!({
            "member": base64(&endpoints.member),
            "manifest": base64(&endpoints.manifest),
        });
    }
    Ok(value)
}
