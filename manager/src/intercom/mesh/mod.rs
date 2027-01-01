pub mod commands;
pub mod devices;
pub mod handshake;
pub mod identity;
pub mod net;
mod outbox;
pub mod peers;
pub mod pqc_kx;
pub(super) mod transport;

/// Concurrent pre-admission TCP handshakes. See `transport::PRE_ADMISSION_LIMIT`.
pub const PRE_ADMISSION_LIMIT: usize = transport::PRE_ADMISSION_LIMIT;
pub const PING_INTERVAL_MS: u64 = transport::PING_INTERVAL_MS;
pub const PONG_WAIT_MS: u64 = transport::PONG_WAIT_MS;
pub const FIRST_BYTE_MS: u64 = transport::FIRST_BYTE_MS;
/// How long a replaced connection is still read. See `transport::DRAIN_GRACE_MS`.
pub const DRAIN_GRACE_MS: u64 = transport::DRAIN_GRACE_MS;
