//! What a v2 link has queued for its socket. Urgent frames go first and
//! between the chunks of a large one; all others go one at a time, in order.

use crate::intercom::{engine, str_field};
use crate::wire::{self, pb::frame::Kind};
use serde_json::Value;
use std::collections::VecDeque;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

/// How many ordered frames are taken off the channel ahead of the socket, so
/// that an urgent one queued behind them is still seen. Past it the channel
/// fills and its senders wait.
const ORDERED_AHEAD: usize = 64;

struct Ordered {
    messages: Vec<Message>,
    /// The request this is, which counts as written from its first message on.
    request: Option<String>,
}

#[derive(Default)]
pub(super) struct Outbox {
    urgent: VecDeque<Message>,
    ordered: VecDeque<Ordered>,
    /// The chunks of the transfer in progress that are still to be written.
    transfer: VecDeque<Message>,
    /// The message just taken was the last chunk of a transfer.
    ended: bool,
    /// The size of the frame that transfer is of.
    whole: usize,
}

impl Outbox {
    pub(super) fn fill(&mut self, out: &mut mpsc::Receiver<Message>) {
        while self.ordered.len() < ORDERED_AHEAD {
            let Ok(message) = out.try_recv() else {
                return;
            };
            self.push(message);
        }
    }

    /// Takes a queued frame. The daemon queues JSON text, which is turned into
    /// protobuf here.
    pub(super) fn push(&mut self, message: Message) {
        match message {
            Message::Text(text) => {
                let value = serde_json::from_str::<Value>(&text).ok();
                let encoded = value.as_ref().and_then(|value| {
                    let frame = wire::direct::encode(value)?;
                    let urgent = matches!(
                        frame.kind,
                        Some(
                            Kind::Receipt(_)
                                | Kind::SendAck(_)
                                | Kind::Error(_)
                                | Kind::Credential(_)
                                | Kind::Presentation(_)
                                | Kind::CredentialBundle(_)
                        )
                    );
                    Some((wire::encode(&frame)?, urgent))
                });
                let (Some(value), Some((encoded, urgent))) = (value, encoded) else {
                    super::transport::mesh_log("dropped a frame that has no v2 form");
                    return;
                };
                if urgent && encoded.len() <= wire::CHUNK {
                    self.urgent.push_back(Message::Binary(encoded.into()));
                    return;
                }
                let request = str_field(&value, "id");
                let request = (!request.is_empty()
                    && value["rpc_reply"] != true
                    && !engine::is_control(&value))
                .then(|| request.to_owned());
                let messages = wire::split(encoded)
                    .into_iter()
                    .map(|piece| Message::Binary(piece.into()))
                    .collect();
                self.ordered.push_back(Ordered { messages, request });
            }
            // A close that reports a fault does not wait for a transfer.
            Message::Close(Some(_)) | Message::Ping(_) | Message::Pong(_) => {
                self.urgent.push_back(message)
            }
            message => self.ordered.push_back(Ordered {
                messages: vec![message],
                request: None,
            }),
        }
    }

    /// The next message to write. `claim` marks a request as written, and says
    /// no for one that nobody waits for any more: that one is dropped.
    pub(super) fn next(&mut self, claim: &impl Fn(&str) -> bool) -> Option<Message> {
        self.ended = false;
        if let Some(message) = self.urgent.pop_front() {
            return Some(message);
        }
        while self.transfer.is_empty() {
            let frame = self.ordered.pop_front()?;
            if frame.request.as_deref().is_none_or(claim) {
                // A single message is not a transfer.
                if frame.messages.len() == 1 {
                    return frame.messages.into_iter().next();
                }
                self.whole = frame.messages.iter().map(Message::len).sum();
                self.transfer = frame.messages.into();
            }
        }
        let message = self.transfer.pop_front();
        self.ended = self.transfer.is_empty();
        message
    }

    /// The size of the transfer the message just taken was written amid.
    pub(super) fn whole(&self) -> usize {
        if self.ended || self.mid_transfer() {
            self.whole
        } else {
            0
        }
    }

    pub(super) fn ended_transfer(&self) -> bool {
        self.ended
    }

    /// Part of a frame has been written and more of it is to come.
    pub(super) fn mid_transfer(&self) -> bool {
        !self.transfer.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn queued(value: Value) -> Message {
        Message::Text(value.to_string().into())
    }

    fn send(id: &str, size: usize) -> Message {
        queued(json!({"type":"send","id":id,"message_id":id,"to":"pi/a","from_mode":"bypass",
            "body":"x".repeat(size)}))
    }

    /// The frames in the order they are complete on the wire.
    fn written(outbox: &mut Outbox, claim: impl Fn(&str) -> bool) -> Vec<String> {
        let mut reader = crate::wire::direct::DirectReader::default();
        let mut frames = Vec::new();
        while let Some(message) = outbox.next(&claim) {
            match message {
                Message::Binary(bytes) => {
                    if let Some(value) = reader.read(&bytes).unwrap() {
                        let id = str_field(&value, "id");
                        frames.push(format!("{} {id}", str_field(&value, "type")));
                    }
                }
                Message::Ping(_) => frames.push("ping".into()),
                _ => frames.push("other".into()),
            }
        }
        frames
    }

    /// A directory stays between the sends around it and an idle notice
    /// behind the message sent before it; receipts, acks and pings do not
    /// wait for any of them.
    #[test]
    fn urgent_frames_go_ahead_and_the_others_keep_their_order() {
        let mut outbox = Outbox::default();
        for message in [
            send("large", 100 * 1024),
            queued(json!({"type":"snapshot","machine_id":"m","sessions":[]})),
            send("small", 1),
            queued(json!({"type":"idle_notice","id":"notice","subscription_id":"s",
                "from":"pi/a","watcher":"pi/b","status":"idle","machine_id":"m"})),
            queued(json!({"type":"idle_subscribe","id":"sub","rpc_reply":true,
                "subscription_id":"s","status":"subscribed"})),
            queued(json!({"type":"send","id":"ack","rpc_reply":true,"message_id":"m",
                "status":"accepted"})),
            queued(json!({"type":"receipt","message_id":"m","from":"pi/a","status":"read"})),
            Message::Ping(Vec::new().into()),
        ] {
            outbox.push(message);
        }
        assert_eq!(
            written(&mut outbox, |_| true),
            [
                "send ack",
                "receipt ",
                "ping",
                "send large",
                "snapshot ",
                "send small",
                "idle_notice notice",
                "idle_subscribe sub",
            ]
        );
    }

    #[test]
    fn urgent_frames_go_between_the_chunks_of_a_transfer() {
        let mut outbox = Outbox::default();
        outbox.push(send("large", 100 * 1024));
        assert!(outbox.next(&|_| true).is_some());
        assert!(outbox.mid_transfer());
        outbox.push(queued(
            json!({"type":"receipt","message_id":"m","from":"pi/a","status":"read"}),
        ));
        let Some(Message::Binary(bytes)) = outbox.next(&|_| true) else {
            panic!("a message");
        };
        let value = crate::wire::direct::DirectReader::default()
            .read(&bytes)
            .unwrap();
        assert_eq!(value.unwrap()["type"], "receipt");
    }

    /// A request that was answered before its turn is not written at all.
    #[test]
    fn a_request_nobody_waits_for_is_dropped_whole() {
        let mut outbox = Outbox::default();
        outbox.push(send("gone", 100 * 1024));
        outbox.push(send("kept", 1));
        assert_eq!(written(&mut outbox, |id| id != "gone"), ["send kept"]);
    }
}
