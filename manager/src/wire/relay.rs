//! Relay frames, to and from the types of the version 1 protocol.

use super::{base64, frame, pb, status_code, status_name, unbase64, Invalid};
use crate::relay::{
    endpoint,
    submission::{Routing, Submission},
    wire::{
        Authority, AuthorityRequest, Deliver, DirectoryPush, Listed, Outcome, Push, ReceiptPush,
        Request, VERSION,
    },
};
use pb::{frame::Kind, push::Kind as PushKind, relay_reply::Outcome as Reply, relay_request::Op};

fn claim(claim: &endpoint::Claim) -> pb::Claim {
    pb::Claim {
        origin: claim.origin.clone(),
        message_id: claim.message_id.clone(),
        nonce: claim.nonce.to_string(),
    }
}

fn claim_from(claim: pb::Claim) -> Result<endpoint::Claim, Invalid> {
    Ok(endpoint::Claim {
        origin: claim.origin,
        message_id: claim.message_id,
        nonce: claim.nonce.parse().map_err(|_| Invalid)?,
    })
}

fn receipt(receipt: &endpoint::Receipt) -> Option<pb::EndpointReceipt> {
    Some(pb::EndpointReceipt {
        member: unbase64(&receipt.member)?,
        proof: unbase64(&receipt.proof)?,
    })
}

fn receipt_from(receipt: pb::EndpointReceipt) -> endpoint::Receipt {
    endpoint::Receipt {
        member: base64(&receipt.member),
        proof: base64(&receipt.proof),
    }
}

fn endpoint_submission(submission: &endpoint::Submission) -> Option<pb::EndpointSubmission> {
    (submission.v == endpoint::VERSION && submission.plaintext).then_some(())?;
    Some(pb::EndpointSubmission {
        body: submission.body.clone(),
        member: unbase64(&submission.member)?,
        authorization: unbase64(&submission.authorization)?,
    })
}

fn endpoint_submission_from(
    submission: pb::EndpointSubmission,
) -> Result<endpoint::Submission, Invalid> {
    Ok(endpoint::Submission {
        v: endpoint::VERSION,
        plaintext: true,
        body: submission.body,
        member: base64(&submission.member),
        authorization: base64(&submission.authorization),
    })
}

pub(crate) fn request(request: &Request) -> Option<pb::Frame> {
    let op = match request {
        Request::List {
            revision, watch, ..
        } => Op::List(pb::ListRequest {
            revision: revision.clone(),
            watch: *watch,
        }),
        Request::Snapshot {
            member, manifest, ..
        } => Op::Snapshot(pb::SnapshotRequest {
            member: unbase64(member)?,
            manifest: unbase64(manifest)?,
        }),
        Request::Send { submission, .. } => Op::Send(pb::Submission {
            member: unbase64(&submission.member)?,
            opaque: unbase64(&submission.opaque)?,
        }),
        Request::PlaintextEndpointSubmit { submission, .. } => {
            Op::EndpointSubmit(endpoint_submission(submission)?)
        }
        Request::EndpointClaim { .. } => Op::EndpointClaim(pb::Empty {}),
        Request::EndpointFinish {
            claim: held,
            receipt: done,
            unknown,
            ..
        } => Op::EndpointFinish(pb::EndpointFinish {
            claim: Some(claim(held)),
            receipt: match done {
                Some(done) => Some(receipt(done)?),
                None => None,
            },
            unknown: *unknown,
        }),
        Request::EndpointStatus { message_id, .. } => Op::EndpointStatus(pb::EndpointStatus {
            message_id: message_id.clone(),
        }),
        Request::Receipt {
            origin_device_id,
            message_id,
            status,
            proof,
            ..
        } => Op::Receipt(pb::RecipientReceipt {
            origin_device_id: origin_device_id.clone(),
            message_id: message_id.clone(),
            status: status_code(status)?,
            proof: unbase64(proof)?,
        }),
        Request::AuthorityReply {
            request_id,
            member,
            error,
            ..
        } => Op::AuthorityReply(pb::AuthorityReply {
            request_id: request_id.clone(),
            member: match member {
                Some(member) => Some(unbase64(member)?),
                None => None,
            },
            error: error.clone(),
        }),
        Request::RenewMember { .. } => Op::RenewMember(pb::Empty {}),
        Request::Flow {
            paused,
            deliveries,
            bytes,
            ..
        } => Op::Flow(pb::Flow {
            paused: paused.clone(),
            deliveries: *deliveries,
            bytes: *bytes,
        }),
    };
    Some(frame(
        request.id(),
        Kind::RelayRequest(pb::RelayRequest { op: Some(op) }),
    ))
}

impl TryFrom<pb::Frame> for Request {
    type Error = Invalid;

    fn try_from(frame: pb::Frame) -> Result<Self, Invalid> {
        let id = frame.id;
        let Some(Kind::RelayRequest(pb::RelayRequest { op: Some(op) })) = frame.kind else {
            return Err(Invalid);
        };
        if !Request::valid_id(&id) {
            return Err(Invalid);
        }
        let v = VERSION;
        Ok(match op {
            Op::List(list) => Request::List {
                v,
                id,
                revision: list.revision,
                watch: list.watch,
            },
            Op::Snapshot(snapshot) => Request::Snapshot {
                v,
                id,
                member: base64(&snapshot.member),
                manifest: base64(&snapshot.manifest),
            },
            Op::Send(send) => {
                Request::Send {
                    v,
                    id,
                    submission: Submission {
                        member: base64(&send.member),
                        opaque: base64(&send.opaque),
                    },
                }
            }
            Op::EndpointSubmit(submission) => Request::PlaintextEndpointSubmit {
                v,
                id,
                submission: endpoint_submission_from(submission)?,
            },
            Op::EndpointClaim(_) => Request::EndpointClaim { v, id },
            Op::EndpointFinish(finish) => Request::EndpointFinish {
                v,
                id,
                claim: claim_from(finish.claim.ok_or(Invalid)?)?,
                receipt: finish.receipt.map(receipt_from),
                unknown: finish.unknown,
            },
            Op::EndpointStatus(status) => Request::EndpointStatus {
                v,
                id,
                message_id: status.message_id,
            },
            Op::Receipt(receipt) => Request::Receipt {
                v,
                id,
                origin_device_id: receipt.origin_device_id,
                message_id: receipt.message_id,
                status: status_name(receipt.status)?,
                proof: base64(&receipt.proof),
            },
            Op::AuthorityReply(reply) => Request::AuthorityReply {
                v,
                id,
                request_id: reply.request_id,
                member: reply.member.map(|member| base64(&member)),
                error: reply.error,
            },
            Op::RenewMember(_) => Request::RenewMember { v, id },
            Op::Flow(flow) => Request::Flow {
                v,
                id,
                paused: flow.paused,
                deliveries: flow.deliveries,
                bytes: flow.bytes,
            },
        })
    }
}

fn listed(listed: &Listed) -> Option<pb::Listed> {
    Some(pb::Listed {
        manifest: unbase64(&listed.manifest)?,
        member: unbase64(&listed.member)?,
        online: listed.online.clone(),
    })
}

pub(crate) fn reply(id: &str, outcome: &Outcome) -> Option<pb::Frame> {
    let outcome = match outcome {
        Outcome::List {
            manifests,
            revision,
        } => Reply::List(pb::ListReply {
            manifests: manifests.iter().map(listed).collect::<Option<_>>()?,
            revision: revision.clone(),
        }),
        Outcome::ListUnchanged {} => Reply::ListUnchanged(pb::Empty {}),
        Outcome::FlowAck {} => Reply::FlowAck(pb::Empty {}),
        Outcome::Snapshot { applied, conflicts } => Reply::Snapshot(pb::SnapshotReply {
            applied: applied.clone(),
            conflicts: conflicts.clone(),
        }),
        Outcome::Accepted {
            message_id,
            status,
            deduplicated,
        } => Reply::Accepted(pb::Accepted {
            message_id: message_id.clone(),
            status: status_code(status)?,
            deduplicated: *deduplicated,
        }),
        Outcome::EndpointQueued {
            message_id,
            deduplicated,
        } => Reply::EndpointQueued(pb::EndpointQueued {
            message_id: message_id.clone(),
            deduplicated: *deduplicated,
        }),
        Outcome::EndpointClaimed { item } => Reply::EndpointClaimed(pb::EndpointClaimed {
            item: match item {
                Some(item) => Some(pb::EndpointItem {
                    dispatch_deadline_ms: item.dispatch_deadline_ms,
                    claim: Some(claim(&item.claim)),
                    submission: Some(endpoint_submission(&item.submission)?),
                }),
                None => None,
            },
        }),
        Outcome::EndpointFinished {} => Reply::EndpointFinished(pb::Empty {}),
        Outcome::EndpointState {
            live,
            receipt: done,
            unknown,
        } => Reply::EndpointState(pb::EndpointState {
            live: *live,
            receipt: match done {
                Some(done) => Some(receipt(done)?),
                None => None,
            },
            unknown: *unknown,
        }),
        Outcome::ReceiptAck { message_id, status } => Reply::ReceiptAck(pb::ReceiptAck {
            message_id: message_id.clone(),
            status: status_code(status)?,
        }),
        Outcome::AuthorityAck {} => Reply::AuthorityAck(pb::Empty {}),
        Outcome::Renewed { member } => Reply::Renewed(pb::Renewed {
            member: unbase64(member)?,
        }),
        Outcome::Error { code, message } => Reply::Error(pb::Error {
            code: code.clone(),
            message: message.clone(),
        }),
    };
    Some(frame(
        id,
        Kind::RelayReply(pb::RelayReply {
            outcome: Some(outcome),
        }),
    ))
}

fn outcome(reply: pb::RelayReply) -> Result<Outcome, Invalid> {
    Ok(match reply.outcome.ok_or(Invalid)? {
        Reply::List(list) => Outcome::List {
            manifests: list
                .manifests
                .into_iter()
                .map(|it| Listed {
                    manifest: base64(&it.manifest),
                    member: base64(&it.member),
                    online: it.online,
                })
                .collect(),
            revision: list.revision,
        },
        Reply::ListUnchanged(_) => Outcome::ListUnchanged {},
        Reply::FlowAck(_) => Outcome::FlowAck {},
        Reply::Snapshot(snapshot) => Outcome::Snapshot {
            applied: snapshot.applied,
            conflicts: snapshot.conflicts,
        },
        Reply::Accepted(accepted) => Outcome::Accepted {
            message_id: accepted.message_id,
            status: status_name(accepted.status)?,
            deduplicated: accepted.deduplicated,
        },
        Reply::EndpointQueued(queued) => Outcome::EndpointQueued {
            message_id: queued.message_id,
            deduplicated: queued.deduplicated,
        },
        Reply::EndpointClaimed(claimed) => Outcome::EndpointClaimed {
            item: match claimed.item {
                Some(item) => Some(Box::new(endpoint::Item {
                    dispatch_deadline_ms: item.dispatch_deadline_ms,
                    claim: claim_from(item.claim.ok_or(Invalid)?)?,
                    submission: endpoint_submission_from(item.submission.ok_or(Invalid)?)?,
                })),
                None => None,
            },
        },
        Reply::EndpointFinished(_) => Outcome::EndpointFinished {},
        Reply::EndpointState(state) => Outcome::EndpointState {
            live: state.live,
            receipt: state.receipt.map(receipt_from),
            unknown: state.unknown,
        },
        Reply::ReceiptAck(ack) => Outcome::ReceiptAck {
            message_id: ack.message_id,
            status: status_name(ack.status)?,
        },
        Reply::AuthorityAck(_) => Outcome::AuthorityAck {},
        Reply::Renewed(renewed) => Outcome::Renewed {
            member: base64(&renewed.member),
        },
        Reply::Error(error) => Outcome::Error {
            code: error.code,
            message: error.message,
        },
    })
}

pub(crate) fn push(push: &Push) -> Option<pb::Frame> {
    let kind = match push {
        Push::Deliver(deliver) => {
            let routing = &deliver.routing;
            PushKind::Deliver(pb::Deliver {
                origin_device_id: deliver.origin_device_id.clone(),
                member: unbase64(&deliver.member)?,
                dispatch_deadline_ms: deliver.dispatch_deadline_ms,
                routing: Some(pb::Routing {
                    message_id: routing.message_id.clone(),
                    expected_recipient_device_id: routing.expected_recipient_device_id.clone(),
                    to_session: routing.to_session.clone(),
                    from_session: routing.from_session.clone(),
                    reply_to: routing.reply_to.clone(),
                    from_mode: routing.from_mode.clone(),
                    created_at_ms: routing.created_at_ms,
                    expires_at_ms: routing.expires_at_ms,
                }),
                opaque: unbase64(&deliver.opaque)?,
            })
        }
        Push::Receipt(receipt) => PushKind::Receipt(pb::ReceiptPush {
            message_id: receipt.message_id.clone(),
            status: status_code(&receipt.status)?,
            authority: match receipt.authority {
                Authority::Relay => pb::Authority::Relay,
                Authority::Recipient => pb::Authority::Recipient,
            } as i32,
            proof: match &receipt.proof {
                Some(proof) => Some(unbase64(proof)?),
                None => None,
            },
        }),
        Push::AuthorityRequest(request) => PushKind::AuthorityRequest(pb::AuthorityRequest {
            request_id: request.request_id.clone(),
            kind: request.kind.clone(),
            device_spki: unbase64(&request.device_spki)?,
            presentation: unbase64(&request.presentation)?,
        }),
        Push::Directory(directory) => PushKind::Directory(pb::DirectoryPush {
            revision: directory.revision.clone(),
        }),
    };
    Some(frame("", Kind::Push(pb::Push { kind: Some(kind) })))
}

fn push_from(push: pb::Push) -> Result<Push, Invalid> {
    Ok(match push.kind.ok_or(Invalid)? {
        PushKind::Deliver(deliver) => {
            let routing = deliver.routing.ok_or(Invalid)?;
            Push::Deliver(Deliver {
                origin_device_id: deliver.origin_device_id,
                member: base64(&deliver.member),
                dispatch_deadline_ms: deliver.dispatch_deadline_ms,
                routing: Routing {
                    message_id: routing.message_id,
                    expected_recipient_device_id: routing.expected_recipient_device_id,
                    to_session: routing.to_session,
                    from_session: routing.from_session,
                    reply_to: routing.reply_to,
                    from_mode: routing.from_mode,
                    created_at_ms: routing.created_at_ms,
                    expires_at_ms: routing.expires_at_ms,
                },
                opaque: base64(&deliver.opaque),
            })
        }
        PushKind::Receipt(receipt) => Push::Receipt(ReceiptPush {
            message_id: receipt.message_id,
            status: status_name(receipt.status)?,
            authority: match pb::Authority::try_from(receipt.authority) {
                Ok(pb::Authority::Relay) => Authority::Relay,
                Ok(pb::Authority::Recipient) => Authority::Recipient,
                _ => return Err(Invalid),
            },
            proof: receipt.proof.map(|proof| base64(&proof)),
        }),
        PushKind::AuthorityRequest(request) => Push::AuthorityRequest(AuthorityRequest {
            request_id: request.request_id,
            kind: request.kind,
            device_spki: base64(&request.device_spki),
            presentation: base64(&request.presentation),
        }),
        PushKind::Directory(directory) => Push::Directory(DirectoryPush {
            revision: directory.revision,
        }),
    })
}

/// What a relay sends a client.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Inbound {
    Reply { id: String, outcome: Outcome },
    Push(Push),
}

impl TryFrom<pb::Frame> for Inbound {
    type Error = Invalid;

    fn try_from(frame: pb::Frame) -> Result<Self, Invalid> {
        match frame.kind.ok_or(Invalid)? {
            Kind::RelayReply(reply) => Ok(Inbound::Reply {
                id: frame.id,
                outcome: outcome(reply)?,
            }),
            Kind::Push(push) => Ok(Inbound::Push(push_from(push)?)),
            _ => Err(Invalid),
        }
    }
}
