//! What an HTTP listener connection may cost before and after authentication.
//!
//! A [`Guest`] is one connection. Until it proves a credential it is only worth
//! its place in the queue: when the listener is full, the guest that has been
//! waiting longest leaves. Real requests finish in milliseconds, so a flood has
//! to open connections faster than that to displace them, while peers that hold
//! a connection open only shorten their own turn.
//!
//! Requests being processed, waiting receives, answers to members that are still
//! being written and upgraded WebSockets are not evictable. Each of those is
//! bounded by its own permits instead.

use http_body_util::{combinators::UnsyncBoxBody, BodyExt};
use hyper::body::Bytes;
use hyper::Response;
use std::any::Any;
use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;
use tokio::time::Sleep;

/// Guests holding less than this are not worth evicting for memory.
const HEAVY: usize = 64 * 1024;

pub(crate) struct Crowd {
    inner: Mutex<Inner>,
    /// Evictable connections.
    guests: usize,
    /// Buffered request bodies and unsent whole responses.
    bytes: usize,
}

#[derive(Default)]
struct Inner {
    next: u64,
    bytes: usize,
    members: HashMap<u64, Member>,
}

struct Member {
    since: u64,
    active: usize,
    bytes: usize,
    evict: Arc<Notify>,
}

impl Inner {
    fn tick(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn remove(&mut self, id: u64) -> Option<Member> {
        let member = self.members.remove(&id)?;
        self.bytes = self.bytes.saturating_sub(member.bytes);
        Some(member)
    }

    fn evict(&mut self, id: u64) {
        if let Some(member) = self.remove(id) {
            member.evict.notify_one();
        }
    }

    fn oldest(&self, min_bytes: usize) -> Option<u64> {
        self.members
            .iter()
            .filter(|(_, member)| member.active == 0 && member.bytes >= min_bytes)
            .min_by_key(|(_, member)| member.since)
            .map(|(id, _)| *id)
    }

    fn enforce(&mut self, guests: usize, bytes: usize) {
        let mut idle = self.members.values().filter(|m| m.active == 0).count();
        while idle > guests {
            let Some(id) = self.oldest(0) else { break };
            self.evict(id);
            idle -= 1;
        }
        while self.bytes > bytes {
            let Some(id) = self.oldest(HEAVY).or_else(|| self.oldest(1)) else {
                break;
            };
            self.evict(id);
        }
    }
}

impl Crowd {
    pub(crate) fn new(guests: usize, bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::default(),
            guests,
            bytes,
        })
    }

    pub(crate) fn admit(self: &Arc<Self>) -> Guest {
        let evict = Arc::new(Notify::new());
        let mut inner = self.inner.lock().unwrap();
        let id = inner.tick();
        inner.members.insert(
            id,
            Member {
                since: id,
                active: 0,
                bytes: 0,
                evict: evict.clone(),
            },
        );
        inner.enforce(self.guests, self.bytes);
        drop(inner);
        Guest {
            crowd: self.clone(),
            id,
            evict,
        }
    }
}

pub(crate) struct Guest {
    crowd: Arc<Crowd>,
    id: u64,
    evict: Arc<Notify>,
}

impl Guest {
    /// Resolves when this connection has to make room for others.
    pub(crate) async fn evicted(&self) {
        self.evict.notified().await;
    }

    /// Hands the connection over to another bound, such as WebSocket admission.
    pub(crate) fn leave(&self) {
        self.crowd.inner.lock().unwrap().remove(self.id);
    }

    pub(crate) fn charge(&self) -> Charge {
        Charge {
            crowd: self.crowd.clone(),
            id: self.id,
            bytes: 0,
        }
    }

    /// Protects the connection while a permit-bounded request uses it. `None`
    /// if it was evicted already.
    pub(crate) fn activate(&self) -> Option<Active> {
        let mut inner = self.crowd.inner.lock().unwrap();
        inner.members.get_mut(&self.id)?.active += 1;
        Some(Active {
            crowd: self.crowd.clone(),
            id: self.id,
            authenticated: false,
        })
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.leave();
    }
}

/// Bytes buffered on behalf of one connection.
pub(crate) struct Charge {
    crowd: Arc<Crowd>,
    id: u64,
    bytes: usize,
}

impl Charge {
    /// False once the connection was evicted, possibly by this very charge.
    pub(crate) fn add(&mut self, bytes: usize) -> bool {
        let mut inner = self.crowd.inner.lock().unwrap();
        let Some(member) = inner.members.get_mut(&self.id) else {
            return false;
        };
        member.bytes += bytes;
        inner.bytes += bytes;
        self.bytes += bytes;
        inner.enforce(self.crowd.guests, self.crowd.bytes);
        inner.members.contains_key(&self.id)
    }

    /// Returns all but `bytes`, after the rest was really freed.
    pub(crate) fn keep(&mut self, bytes: usize) {
        let freed = self.bytes.saturating_sub(bytes);
        self.bytes -= freed;
        let mut inner = self.crowd.inner.lock().unwrap();
        // An evicted or finished connection returned its bytes already.
        if let Some(member) = inner.members.get_mut(&self.id) {
            member.bytes = member.bytes.saturating_sub(freed);
            inner.bytes = inner.bytes.saturating_sub(freed);
        }
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.keep(0);
    }
}

pub(crate) struct Active {
    crowd: Arc<Crowd>,
    id: u64,
    authenticated: bool,
}

impl Active {
    /// A connection that carried a valid request goes back to the end of the
    /// queue; one that did not keeps its old place.
    pub(crate) fn authenticated(&mut self) {
        self.authenticated = true;
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        let mut inner = self.crowd.inner.lock().unwrap();
        let now = inner.tick();
        if let Some(member) = inner.members.get_mut(&self.id) {
            member.active -= 1;
            if self.authenticated {
                member.since = now;
            }
        }
        inner.enforce(self.crowd.guests, self.crowd.bytes);
    }
}

/// Resources a response keeps until its bytes are written or its body is
/// dropped. Travels as a response extension through the OHTTP encapsulation.
#[derive(Clone)]
pub(crate) struct Hold(#[allow(dead_code)] Arc<dyn Any + Send + Sync>);

impl Hold {
    pub(crate) fn new(resources: impl Any + Send + Sync) -> Self {
        Self(Arc::new(resources))
    }

    pub(crate) fn bytes(self, bytes: Bytes) -> Bytes {
        struct Held(Bytes, #[allow(dead_code)] Hold);
        impl AsRef<[u8]> for Held {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }
        if bytes.is_empty() {
            return bytes;
        }
        Bytes::from_owner(Held(bytes, self))
    }

    /// Hyper drops a body once it has queued its last frame, so the frames
    /// themselves have to own the resources.
    pub(crate) fn attach(
        self,
        response: Response<UnsyncBoxBody<Bytes, Infallible>>,
    ) -> Response<UnsyncBoxBody<Bytes, Infallible>> {
        response.map(|body| {
            body.map_frame(move |frame| frame.map_data(|bytes| self.clone().bytes(bytes)))
                .boxed_unsync()
        })
    }
}

/// Fails writes that make no progress for `limit`. A connection without
/// anything to write, such as an idle stream or WebSocket, is never affected.
pub(crate) struct StallGuard<T> {
    io: T,
    limit: Duration,
    stalled: Option<Pin<Box<Sleep>>>,
}

impl<T> StallGuard<T> {
    pub(crate) fn new(io: T, limit: Duration) -> Self {
        Self {
            io,
            limit,
            stalled: None,
        }
    }

    fn watch<R>(
        &mut self,
        cx: &mut Context<'_>,
        polled: Poll<io::Result<R>>,
    ) -> Poll<io::Result<R>> {
        if polled.is_ready() {
            self.stalled = None;
            return polled;
        }
        let limit = self.limit;
        let stalled = self
            .stalled
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)));
        match stalled.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(io::ErrorKind::TimedOut.into())),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for StallGuard<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for StallGuard<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let polled = Pin::new(&mut self.io).poll_write(cx, buf);
        self.watch(cx, polled)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let polled = Pin::new(&mut self.io).poll_write_vectored(cx, bufs);
        self.watch(cx, polled)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let polled = Pin::new(&mut self.io).poll_flush(cx);
        self.watch(cx, polled)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let polled = Pin::new(&mut self.io).poll_shutdown(cx);
        self.watch(cx, polled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    fn evicted(guest: &Guest) -> bool {
        guest.evicted().now_or_never().is_some()
    }

    #[test]
    fn the_longest_waiting_stranger_makes_room() {
        let crowd = Crowd::new(2, 1024);
        let first = crowd.admit();
        let member = crowd.admit();
        let mut active = member.activate().unwrap();
        let second = crowd.admit();
        assert!(!evicted(&first), "protected connections do not count");
        let _third = crowd.admit();
        assert!(evicted(&first));
        assert!(first.activate().is_none());
        // An authenticated connection rejoins as the newest guest.
        active.authenticated();
        drop(active);
        assert!(evicted(&second));
        assert!(!evicted(&member));
    }

    #[test]
    fn stalled_uploads_lose_their_memory_to_newer_ones() {
        let crowd = Crowd::new(8, 10 * HEAVY);
        let (small, stalled, fresh) = (crowd.admit(), crowd.admit(), crowd.admit());
        let mut small_bytes = small.charge();
        let mut stalled_bytes = stalled.charge();
        let mut fresh_bytes = fresh.charge();
        assert!(small_bytes.add(10));
        assert!(stalled_bytes.add(6 * HEAVY));
        assert!(fresh_bytes.add(6 * HEAVY));
        assert!(evicted(&stalled));
        assert!(!stalled_bytes.add(1));
        assert!(!evicted(&small) && !evicted(&fresh));
        drop((small_bytes, stalled_bytes, fresh_bytes));
        assert_eq!(crowd.inner.lock().unwrap().bytes, 0);
    }

    #[tokio::test]
    async fn a_response_keeps_its_resources_until_the_peer_has_read_it() {
        use hyper::{server::conn::http1, service::service_fn};
        use hyper_util::rt::TokioIo;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let budget = Arc::new(tokio::sync::Semaphore::new(1));
        let (mut peer, relay) = tokio::io::duplex(1024);
        let pool = budget.clone();
        let service = service_fn(move |_request| {
            let hold = Hold::new(pool.clone().try_acquire_owned().unwrap());
            let body = http_body_util::Full::new(Bytes::from(vec![b'x'; 64 * 1024])).boxed_unsync();
            async move { Ok::<_, Infallible>(hold.attach(Response::new(body))) }
        });
        let io = TokioIo::new(StallGuard::new(relay, Duration::from_secs(60)));
        let server = tokio::spawn(http1::Builder::new().serve_connection(io, service));
        peer.write_all(b"GET / HTTP/1.1\r\nhost: relay\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut start = [0; 512];
        peer.read_exact(&mut start).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(budget.available_permits(), 0, "released before it was sent");
        peer.read_to_end(&mut Vec::new()).await.unwrap();
        server.await.unwrap().unwrap();
        assert_eq!(budget.available_permits(), 1);
    }
}
