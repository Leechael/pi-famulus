use std::time::Duration;
use tokio::time::Instant;

pub(crate) const MAX_FRAME: usize = 1 << 20;

/// The slowest link a frame is still given time for. Write and reply timeouts
/// keep their old value as a floor and add the transfer time at this rate, so
/// a 1 MiB frame gets 32 s more and a dead peer is still bounded.
pub(crate) const MIN_LINK_BYTES_PER_SEC: u64 = 32 * 1024;

/// Whole seconds: a frame under 32 KiB adds nothing.
pub(crate) fn transfer_time(bytes: usize) -> Duration {
    Duration::from_secs(bytes as u64 / MIN_LINK_BYTES_PER_SEC)
}

/// What was handed to a socket and may not have reached the peer yet, draining
/// at the minimum rate. A write has to wait for what was written before it:
/// the socket takes megabytes into its buffer and returns at once.
#[derive(Debug, Default)]
pub(crate) struct Backlog {
    bytes: u64,
    at: Option<Instant>,
}

impl Backlog {
    /// About the most a socket holds; it also bounds a dead peer.
    const MOST: u64 = 2 * MAX_FRAME as u64;

    fn drain(&mut self) {
        let now = Instant::now();
        let drained = self.at.map_or(0, |at| {
            (now.duration_since(at).as_millis() as u64).saturating_mul(MIN_LINK_BYTES_PER_SEC) / 1000
        });
        self.bytes = self.bytes.saturating_sub(drained);
        self.at = Some(now);
    }

    /// Count a frame about to be written; what to add to its write timeout.
    pub(crate) fn add(&mut self, bytes: usize) -> Duration {
        self.drain();
        self.bytes = (self.bytes + bytes as u64).min(Self::MOST);
        self.remaining()
    }

    pub(crate) fn remaining(&mut self) -> Duration {
        self.drain();
        transfer_time(self.bytes as usize)
    }

    /// The peer has answered a ping: of what was written before it, nothing
    /// is on the way any more. `since` bytes were written after it.
    pub(crate) fn confirm(&mut self, since: u64) {
        self.drain();
        self.bytes = self.bytes.min(since);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn small_frames_keep_the_floor_and_large_ones_add_their_transfer_time() {
        let mut backlog = Backlog::default();
        assert_eq!(backlog.add(100), Duration::ZERO);
        assert_eq!(backlog.add(MAX_FRAME), Duration::from_secs(32));
        // A small frame behind it waits for it.
        assert_eq!(backlog.add(100), Duration::from_secs(32));
        tokio::time::advance(Duration::from_secs(16)).await;
        assert_eq!(backlog.remaining(), Duration::from_secs(16));
        backlog.confirm(0);
        assert_eq!(backlog.add(100), Duration::ZERO);
        for _ in 0..9 {
            backlog.add(MAX_FRAME);
        }
        assert_eq!(backlog.remaining(), Duration::from_secs(64));
    }
}
