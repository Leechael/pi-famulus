//! The v2 protobuf wire format: schema types, their conversion to and from the
//! types the daemon and the relay already work with, and chunking. The schema
//! is `proto/wire.proto`.

#[allow(clippy::all, dead_code)]
#[rustfmt::skip]
pub(crate) mod pb;
pub(crate) mod direct;
pub(crate) mod relay;

#[cfg(test)]
mod tests;

use crate::intercom::mesh::handshake::base64_encode;
use prost::Message as _;

/// Request header that offers v2 on a WebSocket upgrade, and the response
/// header that accepts it. Without the echo both ends speak JSON.
pub(crate) const HEADER: &str = "x-famulus-wire";
pub(crate) const VERSION: &str = "2";

/// A frame larger than this goes as chunks of at most this much.
pub(crate) const CHUNK: usize = 16 * 1024;
pub(crate) const MAX_FRAME: usize = crate::intercom::frame::MAX_FRAME;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Invalid;

pub(crate) fn frame(id: impl Into<String>, kind: pb::frame::Kind) -> pb::Frame {
    pb::Frame {
        id: id.into(),
        kind: Some(kind),
    }
}

/// The first frame of a v2 connection. No windows: nothing is limited yet.
pub(crate) fn settings() -> Vec<u8> {
    frame("", pb::frame::Kind::Settings(pb::Settings::default())).encode_to_vec()
}

pub(crate) fn encode(frame: &pb::Frame) -> Option<Vec<u8>> {
    (frame.encoded_len() <= MAX_FRAME).then(|| frame.encode_to_vec())
}

/// The messages an encoded frame is sent as.
pub(crate) fn split(encoded: Vec<u8>) -> Vec<Vec<u8>> {
    if encoded.len() <= CHUNK {
        return vec![encoded];
    }
    encoded
        .chunks(CHUNK)
        .enumerate()
        .map(|(index, data)| {
            let total_len = if index == 0 { encoded.len() as u32 } else { 0 };
            let chunk = pb::Chunk {
                total_len,
                data: data.to_vec(),
            };
            frame("", pb::frame::Kind::Chunk(chunk)).encode_to_vec()
        })
        .collect()
}

impl pb::Frame {
    pub(crate) fn is_settings(&self) -> bool {
        matches!(self.kind, Some(pb::frame::Kind::Settings(_)))
    }
}

/// Reassembles what `split` cut, for one direction of one connection. Frames
/// that are not chunks may come between the chunks of a transfer.
#[derive(Default)]
pub(crate) struct Reader {
    /// The announced length and what has arrived of it.
    partial: Option<(usize, Vec<u8>)>,
}

impl Reader {
    /// The bytes held of a transfer that is still arriving.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.partial.as_ref().map_or(0, |(_, buffer)| buffer.len())
    }

    /// The frame a message completes, with its encoded length.
    pub(crate) fn read(&mut self, message: &[u8]) -> Result<Option<(pb::Frame, usize)>, Invalid> {
        let decoded = pb::Frame::decode(message).map_err(|_| Invalid)?;
        match decoded.kind {
            Some(pb::frame::Kind::Chunk(chunk)) => {
                if chunk.data.is_empty() || chunk.data.len() > CHUNK {
                    return Err(Invalid);
                }
                let (total, mut buffer) = match (self.partial.take(), chunk.total_len as usize) {
                    (Some(partial), 0) => partial,
                    (None, total) if total > 0 && total <= MAX_FRAME => (total, Vec::new()),
                    _ => return Err(Invalid),
                };
                buffer.extend_from_slice(&chunk.data);
                if buffer.len() < total {
                    self.partial = Some((total, buffer));
                    return Ok(None);
                }
                if buffer.len() != total {
                    return Err(Invalid);
                }
                let whole = pb::Frame::decode(buffer.as_slice()).map_err(|_| Invalid)?;
                match whole.kind {
                    Some(pb::frame::Kind::Chunk(_) | pb::frame::Kind::ChunkAbort(_)) => {
                        Err(Invalid)
                    }
                    _ => Ok(Some((whole, total))),
                }
            }
            Some(pb::frame::Kind::ChunkAbort(_)) => {
                self.partial = None;
                Ok(None)
            }
            _ => Ok(Some((decoded, message.len()))),
        }
    }
}

/// `STATUS_UNKNOWN_SESSION` is `unknown_session`.
fn status_code(name: &str) -> Option<i32> {
    let status = pb::Status::from_str_name(&format!("STATUS_{}", name.to_ascii_uppercase()))?;
    (status != pb::Status::Unspecified).then_some(status as i32)
}

fn status_name(code: i32) -> Result<String, Invalid> {
    match pb::Status::try_from(code) {
        Ok(pb::Status::Unspecified) | Err(_) => Err(Invalid),
        Ok(status) => Ok(status.as_str_name()["STATUS_".len()..].to_ascii_lowercase()),
    }
}

/// The bytes of canonical base64 text, so that encoding them again gives the
/// same text.
fn unbase64(text: &str) -> Option<Vec<u8>> {
    crate::relay::manifest::strict_base64(text).ok()
}

fn base64(bytes: &[u8]) -> String {
    base64_encode(bytes)
}
