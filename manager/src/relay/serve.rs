use super::store::{ConnectionId, Store, sqlite::SqliteStore};
use super::{
    admission::Roots,
    wire::{self, Hello, Ready, Request},
};
use crate::clock::Clock;
use crate::intercom::mesh::handshake::{PreWebSocket, RelayTls, rpk_server_config};
use futures_util::{FutureExt, SinkExt, StreamExt};
use rustls::sign::CertifiedKey;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
#[cfg(test)]
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout_at};
use tokio_tungstenite::tungstenite::Message;

const HANDSHAKE_TIME: Duration = Duration::from_secs(15);
const WRITE_TIME: Duration = Duration::from_secs(10);

/// Milestones describe transport and Store work, never application delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    TlsProof,
    MemberVerified,
    ConnectCommitted,
    ReadyQueued,
    ReadyWritten,
}

pub(super) struct Observer(#[cfg(test)] pub(super) mpsc::Sender<Phase>);

impl Observer {
    fn emit(&self, phase: Phase) {
        #[cfg(test)]
        let _ = self.0.try_send(phase);
        #[cfg(not(test))]
        let _ = phase;
    }
}

pub(super) async fn run(
    listener: TcpListener,
    identity: Arc<CertifiedKey>,
    roots: Vec<Vec<u8>>,
    store: SqliteStore,
    clock: Clock,
    observer: Observer,
    mut stop: oneshot::Receiver<()>,
) -> std::io::Result<()> {
    let roots =
        Roots::new(roots).map_err(|_| std::io::Error::other("invalid relay trust roots"))?;
    let tls =
        rpk_server_config(identity).map_err(|_| std::io::Error::other("invalid relay identity"))?;
    loop {
        let tcp = tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            socket = listener.accept() => socket?.0,
        };
        let deadline = Instant::now() + HANDSHAKE_TIME;
        let (mut socket, principal) = tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            result = async {
                let tls = RelayTls::accept(tcp, tls.clone(), deadline).await.ok()?;
                observer.emit(Phase::TlsProof);
                let spki = tls.peer_spki().to_vec();
                let mut socket = tls.upgrade(deadline).await.ok()?;
                let frame = timeout_at(deadline, socket.next()).await.ok()?.ok()?;
                if socket.early_input().now_or_never().is_some() {
                    let _ = timeout_at(deadline, socket.send(wire::protocol_close())).await;
                    return None;
                }
                let principal = Hello::decode(frame)
                    .and_then(|hello| roots.admit(hello, &spki, clock.now_ms()).ok());
                let Some(principal) = principal else {
                    let _ = timeout_at(deadline, socket.send(wire::unauthenticated_close())).await;
                    return None;
                };
                observer.emit(Phase::MemberVerified);
                Some((socket, principal))
            } => match result {
                Some(admission) => admission,
                None => continue,
            },
        };
        // Don't drop an initiated SQLite operation: its commit could still win.
        let Ok(lease) = store
            .connect(
                principal.into(),
                ConnectionId(uuid::Uuid::new_v4().to_string()),
            )
            .await
        else {
            continue;
        };
        observer.emit(Phase::ConnectCommitted);
        let stopping = tokio::select! {
            biased;
            _ = &mut stop => true,
            _ = async {
                let write_deadline = deadline.min(Instant::now() + WRITE_TIME);
                if socket.early_input().now_or_never().is_some() {
                    let _ = timeout_at(write_deadline, socket.send(wire::protocol_close())).await;
                    return;
                }
                if !write_ready(&mut socket, Ready::frame(&lease), &observer, write_deadline).await {
                    return;
                }
                let mut socket = socket.into_established().await;
                while let Some(frame) = socket.next().await {
                    let deadline = Instant::now() + WRITE_TIME;
                    match frame {
                        Ok(Message::Ping(_) | Message::Pong(_)) => {
                            if !matches!(timeout_at(deadline, socket.flush()).await, Ok(Ok(()))) {
                                return;
                            }
                        }
                        Ok(Message::Close(_)) => {
                            let _ = timeout_at(deadline, socket.flush()).await;
                            return;
                        }
                        Ok(text @ Message::Text(_)) => {
                            let Some(request) = Request::decode(text) else {
                                let _ = timeout_at(deadline, socket.send(wire::protocol_close())).await;
                                return;
                            };
                            if !matches!(timeout_at(deadline, socket.send(request.unavailable())).await, Ok(Ok(()))) {
                                return;
                            }
                        }
                        Ok(Message::Binary(_) | Message::Frame(_)) => {
                            let _ = timeout_at(deadline, socket.send(wire::protocol_close())).await;
                            return;
                        }
                        Err(_) => return,
                    }
                }
            } => false,
        };
        let _ = store.disconnect(&lease).await;
        if stopping {
            return Ok(());
        }
    }
}

async fn write_ready(
    socket: &mut PreWebSocket,
    frame: Message,
    observer: &Observer,
    deadline: Instant,
) -> bool {
    // One staged control frame, written by this same actor. No second writer.
    observer.emit(Phase::ReadyQueued);
    if !matches!(timeout_at(deadline, socket.send(frame)).await, Ok(Ok(()))) {
        return false;
    }
    observer.emit(Phase::ReadyWritten);
    true
}
