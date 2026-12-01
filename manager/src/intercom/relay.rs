#[cfg(test)]
mod tests;
mod tls;
#[cfg(test)]
use super::config::Identity;
#[cfg(test)]
use super::webhook::{post_webhook, post_webhook_message, webhook_timestamp, WebhookMessage};
use super::{
    config::Config,
    frame::MAX_FRAME,
    link::LinkId,
    str_field, Runtime, Shared,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::{
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};
#[allow(unused_imports)] // Re-exported for relay::tests and other intercom modules.
pub(super) use super::delivery::{delivery_lanes, deliver_target, send_receipt, Lanes, LaneCaps, REMOTE_REFUSED};
#[allow(unused_imports)]
pub(super) use super::link_rpc::{
    call, call_machine, call_on, call_on_link, enqueue_control_on, is_control, park_controls,
    send_on, snapshot_rows, snapshot_rows_with_webhooks, spawn_remote_op, status_from_call_error,
    take_parked_controls, REMOTE_OP_TASKS,
};

enum OrderedIncoming {
    Control(Value),
    Reply(Value, oneshot::Sender<Value>),
}
/// Period of the relay directory snapshot.
const RELAY_SNAPSHOT_MS: u64 = 3_000;
const IDLE_CONTROL_QUEUE: usize = 128;
/// Keeps replies ordered behind earlier idle controls without letting a
/// control backlog reject them: only controls count against the cap, and
/// replies are already bounded by the pending-call table.
struct OrderedQueue {
    tx: mpsc::UnboundedSender<OrderedIncoming>,
    controls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}
struct OrderedReceiver {
    rx: mpsc::UnboundedReceiver<OrderedIncoming>,
    controls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}
fn ordered_queue() -> (OrderedQueue, OrderedReceiver) {
    let (tx, rx) = mpsc::unbounded_channel();
    let controls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    (
        OrderedQueue {
            tx,
            controls: controls.clone(),
        },
        OrderedReceiver { rx, controls },
    )
}
impl OrderedQueue {
    fn control(&self, frame: Value) -> Result<(), ()> {
        use std::sync::atomic::Ordering;
        if self.controls.fetch_add(1, Ordering::SeqCst) >= IDLE_CONTROL_QUEUE {
            self.controls.fetch_sub(1, Ordering::SeqCst);
            return Err(());
        }
        let _ = self.tx.send(OrderedIncoming::Control(frame));
        Ok(())
    }
    fn reply(&self, frame: Value, reply: oneshot::Sender<Value>) {
        let _ = self.tx.send(OrderedIncoming::Reply(frame, reply));
    }
}
impl OrderedReceiver {
    async fn recv(&mut self) -> Option<OrderedIncoming> {
        let frame = self.rx.recv().await?;
        if matches!(frame, OrderedIncoming::Control(_)) {
            self.controls
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
        Some(frame)
    }
}
pub(super) const AUTH_RETRY_DELAY: Duration = Duration::from_secs(300);
pub(crate) const BACKOFF_MIN: Duration = Duration::from_secs(1);
pub(crate) const BACKOFF_MAX: Duration = Duration::from_secs(30);
const HEALTHY_SESSION: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub(super) enum TransportError {
    Http { status: u16, reason: String },
    Remote { code: String, reason: String },
    Io(String),
    TlsRecordHeader { prefix: [u8; 5], reason: String },
}
impl TransportError {
    pub(super) fn is_auth(&self) -> bool {
        matches!(self, Self::Http { status: 401, .. })
            || matches!(self,Self::Remote{code,..} if code=="unauthenticated")
    }
    pub(super) fn remote(frame: &Value) -> Self {
        Self::Remote {
            code: str_field(frame, "code").into(),
            reason: str_field(frame, "message").into(),
        }
    }
}
impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http { status, reason } => write!(f, "relay handshake HTTP {status}: {reason}"),
            Self::Remote { code, reason } => write!(f, "{code}: {reason}"),
            Self::Io(reason) | Self::TlsRecordHeader { reason, .. } => f.write_str(reason),
        }
    }
}
impl From<String> for TransportError {
    fn from(value: String) -> Self {
        Self::Io(value)
    }
}
impl From<&str> for TransportError {
    fn from(value: &str) -> Self {
        Self::Io(value.into())
    }
}
impl std::error::Error for TransportError {}

fn transport_error_message(rt: &Runtime, error: &TransportError) -> String {
    let message = error.to_string();
    if !error.is_auth() {
        return message;
    }
    let saved = &rt.identity;
    if !saved.credential.is_empty()
        && saved.server.trim_end_matches('/') == rt.cfg.server.trim_end_matches('/')
        && saved.credential == rt.cfg.token
    {
        format!(
            "{message}; saved device credential {} is in use; remove or replace that file",
            rt.cfg.state_dir.join("device.json").display()
        )
    } else {
        format!(
            "{message}; no saved device credential applies; replace messaging.token with a valid existing device credential for this server"
        )
    }
}

pub(crate) fn next_backoff(cur: Duration) -> (Duration, Duration) {
    let cur = cur.clamp(BACKOFF_MIN, BACKOFF_MAX);
    let bytes = *uuid::Uuid::new_v4().as_bytes();
    let random = u64::from_le_bytes(bytes[..8].try_into().unwrap()) as f64 / u64::MAX as f64;
    (
        Duration::from_secs_f64(cur.as_secs_f64() * (0.75 + random * 0.5)),
        (cur * 2).min(BACKOFF_MAX),
    )
}

struct ObservedTcp {
    stream: tokio::net::TcpStream,
    header: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}
impl std::ops::Deref for ObservedTcp {
    type Target = tokio::net::TcpStream;
    fn deref(&self) -> &Self::Target {
        &self.stream
    }
}
impl tokio::io::AsyncRead for ObservedTcp {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buffer.filled().len();
        let result = std::pin::Pin::new(&mut self.stream).poll_read(cx, buffer);
        if matches!(result, std::task::Poll::Ready(Ok(()))) {
            let mut header = self.header.lock().unwrap();
            let take = (5 - header.len()).min(buffer.filled().len() - before);
            header.extend_from_slice(&buffer.filled()[before..before + take]);
        }
        result
    }
}
impl tokio::io::AsyncWrite for ObservedTcp {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buffer: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.stream).poll_write(cx, buffer)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}
type Socket = WebSocketStream<MaybeTlsStream<ObservedTcp>>;
type Writer = futures_util::stream::SplitSink<Socket, Message>;

pub(super) struct Conn {
    reader: futures_util::stream::SplitStream<Socket>,
    writer: std::sync::Arc<tokio::sync::Mutex<Writer>>,
    clock: crate::clock::Clock,
    last_read: u64,
    failed: tokio::sync::watch::Receiver<Option<TransportError>>,
    failure: tokio::sync::watch::Sender<Option<TransportError>>,
    ping: Option<tokio::task::JoinHandle<()>>,
}
impl Conn {
    pub(super) async fn connect(
        c: &Config,
        clock: crate::clock::Clock,
    ) -> Result<Self, TransportError> {
        let socket = dial_typed(c).await?;
        let (writer, reader) = socket.split();
        let (failure, failed) = tokio::sync::watch::channel(None);
        Ok(Self {
            reader,
            writer: std::sync::Arc::new(tokio::sync::Mutex::new(writer)),
            last_read: clock.now_ms(),
            clock,
            failed,
            failure,
            ping: None,
        })
    }
    pub(super) async fn register(&mut self, registration: Value) -> Result<Value, TransportError> {
        tokio::time::timeout(Duration::from_secs(15), async {
            self.send(Message::Text(registration.to_string().into()))
                .await?;
            loop {
                match self.next().await {
                    Some(Ok(Message::Text(text))) => {
                        let frame: Value = serde_json::from_str(&text)
                            .map_err(|error| TransportError::Io(error.to_string()))?;
                        match str_field(&frame, "type") {
                            "welcome" => return Ok(frame),
                            "error" => return Err(TransportError::remote(&frame)),
                            kind => {
                                return Err(TransportError::Io(format!(
                                    "unexpected relay handshake frame: {kind}"
                                )))
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => self.send(Message::Pong(payload)).await?,
                    Some(Err(error)) => return Err(error),
                    Some(Ok(Message::Close(_))) | None => {
                        return Err("relay closed before welcome".into())
                    }
                    _ => {}
                }
            }
        })
        .await
        .map_err(|_| TransportError::Io("relay welcome timed out".into()))?
    }
    pub(super) fn start_ping(&mut self) {
        if self.ping.is_some() {
            return;
        }
        let clock = self.clock.clone();
        let writer = self.writer.clone();
        let failure = self.failure.clone();
        let mut failed = self.failed.clone();
        self.ping = Some(tokio::spawn(async move {
            loop {
                tokio::select! {
                    _=failed.changed()=>break,
                    _=clock.sleep("intercom-relay-ping",Duration::from_secs(20))=>{
                        if let Err(error)=write_frame(&writer,&failed,Message::Ping(Vec::new().into())).await {
                            failure.send_replace(Some(error));
                            break;
                        }
                    }
                }
            }
        }));
    }
    pub(super) async fn send(&mut self, message: Message) -> Result<(), TransportError> {
        let result = write_frame(&self.writer, &self.failed, message).await;
        if let Err(error) = &result {
            self.failure.send_replace(Some(error.clone()));
        }
        result
    }
    pub(super) async fn next(&mut self) -> Option<Result<Message, TransportError>> {
        if let Some(error) = self.failed.borrow().clone() {
            return Some(Err(error));
        }
        let remaining =
            60_000u64.saturating_sub(self.clock.now_ms().saturating_sub(self.last_read));
        let frame = tokio::select! {
            biased;
            _=self.failed.changed()=>return self.failed.borrow().clone().map(Err),
            _=self.clock.sleep("intercom-relay-read",Duration::from_millis(remaining))=>{
                let error=TransportError::Io("relay websocket read timed out".into());
                self.failure.send_replace(Some(error.clone()));
                return Some(Err(error));
            },
            frame=self.reader.next()=>frame,
        };
        match frame {
            Some(Ok(frame)) => {
                if matches!(
                    frame,
                    Message::Text(_) | Message::Binary(_) | Message::Ping(_)
                ) {
                    self.last_read = self.clock.now_ms();
                }
                Some(Ok(frame))
            }
            Some(Err(error)) => {
                let error = TransportError::Io(error.to_string());
                self.failure.send_replace(Some(error.clone()));
                Some(Err(error))
            }
            None => None,
        }
    }
}
impl Drop for Conn {
    fn drop(&mut self) {
        if let Some(task) = self.ping.take() {
            task.abort();
        }
    }
}
async fn write_frame(
    writer: &std::sync::Arc<tokio::sync::Mutex<Writer>>,
    failed: &tokio::sync::watch::Receiver<Option<TransportError>>,
    message: Message,
) -> Result<(), TransportError> {
    let mut writer = writer.lock().await;
    if let Some(error) = failed.borrow().clone() {
        return Err(error);
    }
    tokio::time::timeout(Duration::from_secs(10), writer.send(message))
        .await
        .map_err(|_| TransportError::Io("relay websocket write timed out".into()))?
        .map_err(|error| TransportError::Io(error.to_string()))
}
#[cfg(test)]
async fn dial(c: &Config) -> Result<Socket, String> {
    dial_typed(c).await.map_err(|error| error.to_string())
}
async fn dial_typed(c: &Config) -> Result<Socket, TransportError> {
    match dial_attempt(c).await {
        Err(TransportError::TlsRecordHeader { prefix, .. }) if prefix == *b"HTTP/" => {
            Err(TransportError::Io(
                "relay server answered TLS with cleartext HTTP; refusing to send the relay token \
                 unencrypted (configure an http:// or ws:// server URL to opt in)"
                    .into(),
            ))
        }
        result => result,
    }
}
async fn dial_attempt(c: &Config) -> Result<Socket, TransportError> {
    let mut url =
        reqwest::Url::parse(&c.server).map_err(|error| TransportError::Io(error.to_string()))?;
    let scheme = match url.scheme() {
        "https" | "wss" => "wss",
        "http" | "ws" => "ws",
        _ => return Err("relay URL must use http(s) or ws(s)".into()),
    };
    url.set_scheme(scheme)
        .map_err(|_| TransportError::Io("invalid relay URL".into()))?;
    url.set_path("/v1/relay");
    url.set_query(None);
    url.set_fragment(None);
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|error| TransportError::Io(error.to_string()))?;
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {}", c.token)
            .parse()
            .map_err(|_| TransportError::Io("invalid bearer credential".into()))?,
    );
    let header = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = header.clone();
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        let host = url
            .host_str()
            .ok_or_else(|| TransportError::Io("relay host missing".into()))?
            .trim_matches(['[', ']']);
        // Prepare TLS before connecting so the ClientHello follows the TCP
        // handshake immediately.
        let connector = tls::connector(c.tls_insecure).map_err(TransportError::Io)?;
        let stream = tokio::net::TcpStream::connect((
            host,
            url.port_or_known_default()
                .unwrap_or(if scheme == "wss" { 443 } else { 80 }),
        ))
        .await
        .map_err(|error| TransportError::Io(error.to_string()))?;
        stream
            .set_nodelay(true)
            .map_err(|error| TransportError::Io(error.to_string()))?;
        tokio_tungstenite::client_async_tls_with_config(
            request,
            ObservedTcp {
                stream,
                header: observed,
            },
            Some(
                tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
                    .max_message_size(Some(MAX_FRAME))
                    .max_frame_size(Some(MAX_FRAME)),
            ),
            Some(connector),
        )
        .await
        .map(|(socket, _)| socket)
        .map_err(|error| {
            let record_header = match &error {
                tokio_tungstenite::tungstenite::Error::Io(io) => io
                    .get_ref()
                    .and_then(|cause| cause.downcast_ref::<rustls::Error>())
                    .is_some_and(|error| matches!(error, rustls::Error::InvalidMessage(_))),
                tokio_tungstenite::tungstenite::Error::Tls(
                    tokio_tungstenite::tungstenite::error::TlsError::Rustls(error),
                ) => matches!(error, rustls::Error::InvalidMessage(_)),
                _ => false,
            };
            if record_header {
                let mut prefix = [0; 5];
                let header = header.lock().unwrap();
                prefix[..header.len()].copy_from_slice(&header);
                return TransportError::TlsRecordHeader {
                    prefix,
                    reason: error.to_string(),
                };
            }
            match error {
                tokio_tungstenite::tungstenite::Error::Http(response) => TransportError::Http {
                    status: response.status().as_u16(),
                    reason: response
                        .body()
                        .as_ref()
                        .map(|body| {
                            String::from_utf8_lossy(&body[..body.len().min(512)])
                                .trim()
                                .to_string()
                        })
                        .unwrap_or_default(),
                },
                error => TransportError::Io(error.to_string()),
            }
        })
    })
    .await
    .map_err(|_| TransportError::Io("relay dial timed out".into()))?;
    result
}
/// Aborts the wrapped task when dropped, so aborting the supervisor never
/// leaves its relay task running on its own.
struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
/// Best-effort diagnostics: unlike `eprintln!`, a closed or broken stderr
/// must not be able to panic the relay.
fn log_line(message: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "intercom relay: {message}");
}
fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    match payload.downcast::<String>() {
        Ok(text) => *text,
        Err(payload) => payload
            .downcast_ref::<&str>()
            .map_or_else(|| "unknown panic".into(), |text| (*text).into()),
    }
}
/// Runs [`run`] under supervision: if the relay task ever ends while the
/// bridge is not stopping (a panic, or an early return), the reason becomes
/// the relay error and the task is restarted after a backoff that
/// `Runtime::relay_reconnect_now` can cut short.
pub async fn supervise(rt: Shared) {
    let link_id = LinkId::LegacyRelay;
    supervise_with(rt, link_id, |rt| tokio::spawn(run(rt, link_id))).await
}
async fn supervise_with(
    rt: Shared,
    link_id: LinkId,
    start: impl Fn(Shared) -> tokio::task::JoinHandle<()>,
) {
    let mut stop = rt.stop.subscribe();
    let mut delay = BACKOFF_MIN;
    loop {
        if *stop.borrow() {
            break;
        }
        let mut task = AbortOnDrop(start(rt.clone()));
        let joined = (&mut task.0).await;
        if *stop.borrow() {
            break;
        }
        let reason = match joined {
            Ok(()) => "relay task exited unexpectedly".to_string(),
            Err(error) if error.is_panic() => {
                format!("relay task panicked: {}", panic_message(error.into_panic()))
            }
            Err(error) => format!("relay task failed: {error}"),
        };
        let (wait, next) = next_backoff(delay);
        let wake = {
            // A panic may have poisoned the lock; the state is still usable.
            let mut state = rt.state.lock().unwrap_or_else(|e| e.into_inner());
            // The dead session's sender no longer reaches a writer.
            let link = state.links.get_mut(link_id);
            link.connection.writer = None;
            link.error = reason.clone();
            link.retry_at_ms = Some(rt.clock.now_ms().saturating_add(wait.as_millis() as u64));
            link.wake.clone()
        };
        log_line(&reason);
        tokio::select! {
            _ = stop.changed() => break,
            _ = wake.notified() => {}
            _ = rt.clock.sleep("intercom-relay-restart", wait) => {}
        }
        rt.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .links
            .get_mut(link_id)
            .retry_at_ms = None;
        delay = next;
    }
}
async fn run(rt: Shared, link_id: LinkId) {
    let mut stop = rt.stop.subscribe();
    let wake = rt.state.lock().unwrap().links.get(link_id).wake.clone();
    let mut delay = BACKOFF_MIN;
    let mut idle_tasks = tokio::task::JoinSet::new();
    // Keep one bounded operation pool across reconnects. Side-effecting
    // Herdr calls must finish their ownership bookkeeping even if the reply
    // path disappears; responses are separately gated by session generation.
    let mut op_tasks = tokio::task::JoinSet::new();
    let deliveries = delivery_lanes(&rt, link_id);
    loop {
        while idle_tasks.try_join_next().is_some() {}
        while op_tasks.try_join_next().is_some() {}
        if *stop.borrow() {
            break;
        }
        // An attempt starts now: no retry is pending, and a reconnect request
        // that arrived before this point is already satisfied.
        rt.state.lock().unwrap().links.get_mut(link_id).retry_at_ms = None;
        let _ = futures_util::FutureExt::now_or_never(wake.notified());
        let mut welcomed = None;
        let result = session(
            rt.clone(),
            link_id,
            &mut idle_tasks,
            &mut op_tasks,
            &deliveries,
            &mut welcomed,
        )
        .await;
        if *stop.borrow() {
            break;
        }
        // A relay that welcomes and then drops at once must not defeat backoff.
        if welcomed.is_some_and(|at| {
            rt.clock.now_ms().saturating_sub(at) >= HEALTHY_SESSION.as_millis() as u64
        }) {
            delay = BACKOFF_MIN;
        }
        let (mut wait, next) = next_backoff(delay);
        let mut failure = None;
        if let Err(error) = result {
            if error.is_auth() {
                wait = AUTH_RETRY_DELAY;
            }
            failure = Some(transport_error_message(&rt, &error));
        }
        {
            // Error and schedule are published together.
            let mut state = rt.state.lock().unwrap();
            let link = state.links.get_mut(link_id);
            if let Some(error) = &failure {
                link.error = error.clone();
            }
            link.retry_at_ms = Some(rt.clock.now_ms().saturating_add(wait.as_millis() as u64));
        }
        if let Some(error) = failure {
            log_line(&error);
        }
        tokio::select! {_=stop.changed()=>break,_=wake.notified()=>{},_=rt.clock.sleep("intercom-relay-reconnect",wait)=>{}}
        delay = next;
    }
}
/// naming it. Peers can then neither reach it nor accept it as a watcher.
fn relay_conflicts(sent: &[Value], directory: &[Value], ours: &[&str]) -> Vec<Value> {
    sent.iter()
        .filter_map(|row| {
            let id = str_field(row, "id");
            let listed = directory.iter().find(|v| str_field(v, "id") == id);
            if listed.is_some_and(|v| ours.contains(&str_field(v, "machine_id"))) {
                return None;
            }
            let owner_id = listed.map_or("", |v| str_field(v, "machine_id"));
            let owner = listed
                .map(|v| str_field(v, "machine_name"))
                .filter(|name| !name.is_empty())
                .unwrap_or(owner_id);
            Some(json!({"id":id,"name":str_field(row,"name"),"owner":owner,"owner_id":owner_id}))
        })
        .collect()
}
/// Snapshots awaiting their directory reply; a relay that never answers
/// `list` must not grow the queue.
const RELAY_SENT_PENDING: usize = 8;
/// Records the relay's view of our snapshot, logging only when the set of
/// conflicting ids changes so a persistent conflict is not repeated per tick.
fn note_relay_conflicts(rt: &Shared, link_id: LinkId, directory: &[Value], welcomed_as: &str) {
    let mut state = rt.state.lock().unwrap();
    let connection = &mut state.links.get_mut(link_id).connection;
    let Some(sent) = connection.sent.pop_front() else {
        return;
    };
    let conflicts = relay_conflicts(
        &sent,
        directory,
        &[
            welcomed_as,
            rt.machine.as_str(),
            rt.identity.device_id.as_str(),
        ],
    );
    let ids = |rows: &[Value]| {
        rows.iter()
            .map(|v| str_field(v, "id").to_string())
            .collect::<Vec<_>>()
    };
    if ids(&conflicts) != ids(&connection.conflicts) {
        if conflicts.is_empty() {
            eprintln!("intercom relay: every local session is published");
        } else {
            eprintln!(
                "intercom relay: {} local session(s) are not published because the relay assigns them to another device; peers cannot reach them or accept them as idle watchers until they restart with a new id: {}",
                conflicts.len(),
                describe_conflicts(&conflicts)
            );
        }
    }
    connection.conflicts = conflicts;
}
pub(super) fn describe_conflicts(conflicts: &[Value]) -> String {
    conflicts
        .iter()
        .map(|v| match str_field(v, "owner") {
            "" => format!("{} (not listed)", str_field(v, "id")),
            owner => format!("{} (owned by {owner})", str_field(v, "id")),
        })
        .collect::<Vec<_>>()
        .join(", ")
}
async fn session(
    rt: Shared,
    link_id: LinkId,
    idle_tasks: &mut tokio::task::JoinSet<()>,
    op_tasks: &mut tokio::task::JoinSet<()>,
    deliveries: &Lanes<Value>,
    welcomed: &mut Option<u64>,
) -> Result<(), TransportError> {
    let mut ws = Conn::connect(&rt.cfg, rt.clock.clone()).await?;
    let welcome=ws.register(json!({"type":"register","machine_id":rt.machine,"machine_name":rt.cfg.name,"device_id":rt.identity.device_id})).await?;
    *welcomed = Some(rt.clock.now_ms());
    ws.start_ping();
    let (tx, mut rx) = mpsc::channel::<super::Push>(128);
    let generation = loop {
        let mut batch = {
            let mut state = rt.state.lock().unwrap();
            let batch = take_parked_controls(&mut state, link_id);
            if batch.is_empty() {
                let link = state.links.get_mut(link_id);
                let connection = &mut link.connection;
                connection.generation = connection.generation.wrapping_add(1);
                connection.message_ids = welcome["send_message_id_v1"].as_bool() == Some(true);
                connection.writer = Some(tx.clone());
                link.error.clear();
                break connection.generation;
            }
            batch
        };
        while let Some(frame) = batch.pop_front() {
            if let Err(error) = ws.send(Message::Text(frame.to_string().into())).await {
                batch.push_front(frame);
                park_controls(rt.state.lock().unwrap().links.get_mut(link_id), batch);
                return Err(error);
            }
        }
    };
    let (idle_tx, mut idle_rx) = ordered_queue();
    let idle_runtime = rt.clone();
    let idle_writer = tx.clone();
    idle_tasks.spawn(async move {
        while let Some(frame) = idle_rx.recv().await {
            match frame {
                OrderedIncoming::Reply(value, reply) => {
                    let _ = reply.send(value);
                }
                OrderedIncoming::Control(frame) => {
                    if let Some(response) = idle_runtime.idle_wire_on(link_id, frame).await {
                        let _ = idle_writer.send(response.into()).await;
                    }
                }
            }
        }
    });
    let mut failed_control = None;
    let mut stop = rt.stop.subscribe();
    // A stop signaled before or during the handshake must not be missed just
    // because the subscription was only taken after registration.
    if *stop.borrow() {
        return Ok(());
    }
    // Snapshot cadence on the daemon clock (simulated under the test clock).
    // A deadline rather than a fresh sleep per pass, so frames handled by the
    // other branches never postpone it; the first snapshot goes out at once,
    // as an interval's first tick did. Capped at one period so a wall-clock
    // step back cannot delay a snapshot beyond it.
    let mut snapshot_at = rt.clock.now_ms();
    let result = loop {
        let snapshot_in = Duration::from_millis(
            snapshot_at
                .saturating_sub(rt.clock.now_ms())
                .min(RELAY_SNAPSHOT_MS),
        );
        tokio::select! {
            _=stop.changed()=>break Ok(()),
            _=rt.clock.sleep("intercom-relay-snapshot", snapshot_in)=>{snapshot_at=rt.clock.now_ms().saturating_add(RELAY_SNAPSHOT_MS);let local=snapshot_rows(rt.directory().await);{let mut state=rt.state.lock().unwrap();let sent=&mut state.links.get_mut(link_id).connection.sent;if sent.len()>=RELAY_SENT_PENDING{sent.pop_front();}sent.push_back(local.iter().map(|v|json!({"id":v["id"],"name":v["name"]})).collect());}let frame=json!({"type":"snapshot","machine_id":rt.machine,"sessions":local});if let Err(e)=ws.send(Message::Text(frame.to_string().into())).await{break Err(e);}
            if let Err(e)=ws.send(Message::Text(json!({"type":"list","id":"directory"}).to_string().into())).await{break Err(e);}}
            req=rx.recv()=>{if let Some(packet)=req{let v=packet.value;let result=ws.send(Message::Text(v.to_string().into())).await;drop(packet.fence);if let Err(e)=result{if is_control(&v){failed_control=Some(v);}break Err(e);}}}
            msg=ws.next()=>match msg{
                Some(Ok(Message::Text(t)))=>{
                    let v:Value=match serde_json::from_str(&t){Ok(v)=>v,Err(e)=>break Err(TransportError::Io(e.to_string()))};
                    let pending={rt.state.lock().unwrap().links.get_mut(link_id).connection.take_pending(generation,str_field(&v,"id"))};if let Some(p)=pending{idle_tx.reply(v,p);continue;}
                    if v["rpc_reply"]==true{continue;}
                    if str_field(&v,"id")=="directory"{let listed=v["sessions"].as_array().cloned().unwrap_or_default();note_relay_conflicts(&rt,link_id,&listed,str_field(&welcome,"machine_id"));rt.state.lock().unwrap().links.get_mut(link_id).connection.directory=listed.into_iter().filter(|s|str_field(s,"machine_id")!=rt.machine).collect();continue;}
                    match str_field(&v,"type"){
                        "idle_subscribe"|"idle_cancel"|"idle_notice"=>{if v["rpc_reply"]!=true&&idle_tx.control(v).is_err(){break Err("idle relay control queue capacity reached".into());}}
                        "receipt"=>{
                            let mid=str_field(&v,"message_id");let reporter=str_field(&v,"from");let status=str_field(&v,"status");
                            let origin={let mut state=rt.state.lock().unwrap();
                                let rekey=state.links.get(link_id).legacy_active.as_ref().filter(|a|a.origin==str_field(&v,"session_id")&&a.target==reporter&&a.current_id==a.private_id&&!state.messages.contains_key(mid)&&super::deliveries::rank(status)>0).map(|a|a.current_id.clone());
                                if let Some(private)=rekey{if state.rekey_delivery(&private,mid).is_ok(){if let Some(active)=state.links.get_mut(link_id).legacy_active.as_mut(){active.current_id=mid.into();}}}
                                state.relay_receipt_origin(link_id,mid,reporter,str_field(&v,"session_id"))};
                            if let Some(origin)=origin {
                                if origin.starts_with("claude/"){rt.receipt_with_reason(mid,reporter,status,str_field(&v,"drop_reason")).await;}else{
                                    rt.record_status(mid,status,true);
                                    let _=rt.push(&origin,json!({"type":"receipt","from":reporter,"status":status,"message_id":mid})).await;
                                }
                            }
                        }
                        "deliver"=>{
                            let target=deliver_target(&v).to_string();
                            if let Err(v)=deliveries.push(&target,v){
                                eprintln!("intercom relay: delivery queue for {target} full; dropped {}",str_field(&v,"message_id"));
                                if !str_field(&v,"message_id").is_empty(){
                                    let rt=rt.clone();
                                    let mid=str_field(&v,"message_id").to_string();
                                    let nack_mid=mid.clone();
                                    if !spawn_remote_op(op_tasks,async move{send_receipt(&rt,link_id,&nack_mid,&target,"dropped").await;}){
                                        eprintln!("intercom relay: operation pool full; delivery nack for {mid} abandoned");
                                    }
                                }
                            }
                        }
                        "status"|"workspace_list"|"workspace_create"|"workspace_close"|"session_create"|"session_close"|"agent_prompt"|"agent_keys"|"agent_read"|"agent_wait"=>{
                            let request_id=v["id"].clone();
                            let spawned = spawn_remote_op(op_tasks,{
                                let rt=rt.clone();
                                async move{
                                let mut req=v.clone();req["op"]=v["type"].clone();req["machine"]=json!(rt.machine);req["to"]=if str_field(&v,"type")=="workspace_close"{v["workspace_id"].clone()}else{v["session_id"].clone()};req["workspace"]=v["workspace_id"].clone();
                                let mut response=if rt.cfg.remote_messages=="refuse"{json!({"type":"error","code":"refused","message":REMOTE_REFUSED})}else{
                                    let result=if str_field(&v,"type")=="status"{{let mut report=rt.status_report().await;if let Some(fields)=report.as_object_mut(){fields.remove("mcp_token_file");}Ok(json!({"report":report}))}}else{super::herdr::dispatch_relay(&rt,&req).await};
                                    match result{Ok(v)=>v,Err(e)=>json!({"type":"error","code":"unavailable","message":e})}
                                };
                                response["id"]=v["id"].clone();if response.get("type").is_none(){response["type"]=v["type"].clone();}
                                let tx={let state=rt.state.lock().unwrap();let connection=&state.links.get(link_id).connection;(connection.generation==generation).then(||connection.writer.clone()).flatten()};if let Some(tx)=tx{let _=tx.send(response.into()).await;}
                                }
                            });
                            if !spawned {
                                let mut response=json!({"type":"error","code":"unavailable","message":"relay operation capacity reached; retry later"});
                                response["id"]=request_id;
                                if let Some(tx)=rt.state.lock().unwrap().links.get(link_id).connection.writer.clone(){
                                    let _=tx.try_send(response.into());
                                }
                            }
                        }
                        _=>{}
                    }
                },
                Some(Ok(Message::Ping(p)))=>if let Err(e)=ws.send(Message::Pong(p)).await{break Err(e);},
                Some(Ok(Message::Close(_)))|None=>break Err("relay disconnected".into()),
                Some(Err(e))=>break Err(e),_=>{}
            }
        }
    };
    finish_session(&rt, link_id, &mut rx, failed_control);
    result
}

fn finish_session(
    rt: &Runtime,
    link_id: LinkId,
    rx: &mut mpsc::Receiver<super::Push>,
    failed_control: Option<Value>,
) {
    let mut state = rt.state.lock().unwrap();
    let link = state.links.get_mut(link_id);
    link.connection.writer = None;
    rx.close();
    let mut unsent = std::collections::VecDeque::new();
    if let Some(frame) = failed_control {
        unsent.push_back(frame);
    }
    while let Ok(frame) = rx.try_recv() {
        if is_control(&frame.value) {
            unsent.push_back(frame.value);
        }
    }
    park_controls(link, unsent);
    state.links.clear_connection(link_id);
}

#[cfg(test)]
mod webhook_tests {
    use super::*;

    #[tokio::test]
    async fn webhook_tls_uses_native_roots_and_standard_verification_not_relay_insecure() {
        if let Ok(url) = std::env::var("PI_FAMULUS_WEBHOOK_TLS_URL") {
            let config = Config {
                tls_insecure: true,
                ..Config::default()
            };
            let result = post_webhook(
                &config, &url, "secret", "hmac", "hermes", "sender", "body", "tls-id",
            )
            .await;
            if std::env::var("PI_FAMULUS_WEBHOOK_TLS_CASE").unwrap() == "trusted" {
                assert_eq!(
                    result.unwrap_or_else(|error| panic!(
                        "{error}; trust store held {} roots from SSL_CERT_FILE={:?}",
                        super::super::tls::native_roots().len(),
                        std::env::var_os("SSL_CERT_FILE")
                    )),
                    "delivered"
                );
            } else {
                assert!(
                    result.is_err(),
                    "messaging.tlsInsecure disabled webhook certificate validation"
                );
            }
            return;
        }
        let directory = StateDir::new();
        std::fs::create_dir(&directory.0).unwrap();
        // An explicit config: OpenSSL 1.1's default v3_ca section would
        // duplicate basicConstraints alongside -addext, which webpki rejects.
        std::fs::write(directory.0.join("root.cnf"), "[req]\ndistinguished_name=dn\nx509_extensions=root\nprompt=no\n[dn]\nCN=Webhook fixture root\n[root]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n").unwrap();
        std::fs::write(directory.0.join("leaf.cnf"), "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n").unwrap();
        for args in [
            vec![
                "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "root.key", "-out",
                "root.pem", "-days", "1", "-config", "root.cnf",
            ],
            vec![
                "req",
                "-new",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                "leaf.key",
                "-out",
                "leaf.csr",
                "-subj",
                "/CN=localhost",
            ],
            vec![
                "x509",
                "-req",
                "-in",
                "leaf.csr",
                "-CA",
                "root.pem",
                "-CAkey",
                "root.key",
                "-CAcreateserial",
                "-out",
                "leaf.pem",
                "-days",
                "1",
                "-extfile",
                "leaf.cnf",
            ],
            vec![
                "x509", "-in", "leaf.pem", "-outform", "DER", "-out", "leaf.der",
            ],
            vec![
                "pkcs8",
                "-topk8",
                "-nocrypt",
                "-in",
                "leaf.key",
                "-outform",
                "DER",
                "-out",
                "leaf-key.der",
            ],
        ] {
            let output = crate::sys::command_std("openssl")
                .args(args)
                .current_dir(&directory.0)
                .output()
                .expect("OpenSSL certificate fixture is required");
            assert!(
                output.status.success(),
                "OpenSSL fixture failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        for trusted in [true, false] {
            let versions: &[&rustls::SupportedProtocolVersion] = if trusted {
                &[&rustls::version::TLS12]
            } else {
                &[&rustls::version::TLS13]
            };
            let tls = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_protocol_versions(versions)
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(
                    std::fs::read(directory.0.join("leaf.der")).unwrap(),
                )],
                rustls::pki_types::PrivateKeyDer::Pkcs8(
                    std::fs::read(directory.0.join("leaf-key.der"))
                        .unwrap()
                        .into(),
                ),
            )
            .unwrap();
            let tls = std::sync::Arc::new(tls);
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stopping = stop.clone();
            let worker = std::thread::spawn(move || {
                use std::io::{BufRead as _, Read as _, Write as _};
                let mut accepted = 0;
                let mut requests = 0;
                while !stopping.load(std::sync::atomic::Ordering::Acquire) {
                    let stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(error) => panic!("TLS fixture accept: {error}"),
                    };
                    accepted += 1;
                    // BSD-derived systems inherit O_NONBLOCK from the listener.
                    stream.set_nonblocking(false).unwrap();
                    // Only a wedged-fixture guard, as long as the client's own
                    // 10s timeout: a shorter one turns a slow client into a
                    // retry and a second accept.
                    stream
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    let stream = rustls::StreamOwned::new(
                        rustls::ServerConnection::new(tls.clone()).unwrap(),
                        stream,
                    );
                    let mut reader = std::io::BufReader::new(stream);
                    let mut length = 0;
                    let mut complete = false;
                    loop {
                        let mut line = String::new();
                        if !matches!(reader.read_line(&mut line), Ok(count) if count > 0) {
                            break;
                        }
                        if line == "\r\n" {
                            complete = true;
                            break;
                        }
                        if let Some(value) =
                            line.to_ascii_lowercase().strip_prefix("content-length:")
                        {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    if complete {
                        let mut body = vec![0; length];
                        reader.read_exact(&mut body).unwrap();
                        requests += 1;
                        reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
                        reader.get_mut().flush().unwrap();
                    }
                }
                (accepted, requests)
            });
            let output = crate::sys::command_std(std::env::current_exe().unwrap())
                .args(["--exact", "intercom::relay::webhook_tests::webhook_tls_uses_native_roots_and_standard_verification_not_relay_insecure", "--nocapture"])
                .env("PI_FAMULUS_WEBHOOK_TLS_URL", format!("https://{address}/hook"))
                .env("PI_FAMULUS_WEBHOOK_TLS_CASE", if trusted { "trusted" } else { "untrusted" })
                .env("SSL_CERT_FILE", directory.0.join(if trusted { "root.pem" } else { "absent.pem" }))
                .env("SSL_CERT_DIR", directory.0.join("absent-dir"))
                .env_remove("PI_FAMULUS_TEST_CLOCK")
                .output().unwrap();
            stop.store(true, std::sync::atomic::Ordering::Release);
            let (accepted, requests) = worker.join().unwrap();
            if !output.status.success() {
                let describe = |args: &[&str]| {
                    crate::sys::command_std("openssl")
                        .args(args)
                        .current_dir(&directory.0)
                        .output()
                        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                        .unwrap_or_default()
                };
                panic!(
                    "TLS case trusted={trusted} failed:\n{}\n{}\n{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                    describe(&["version"]),
                    describe(&["x509", "-in", "root.pem", "-noout", "-text"])
                );
            }
            assert_eq!(accepted, if trusted { 1 } else { 3 });
            assert_eq!(requests, usize::from(trusted));
        }
    }

    async fn redirect_peer(
        status: u16,
        location: String,
    ) -> (
        String,
        oneshot::Receiver<(String, Vec<u8>)>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut headers = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                headers.push_str(&line);
            }
            let mut raw = vec![0; length];
            reader.read_exact(&mut raw).await.unwrap();
            tx.send((headers, raw)).unwrap();
            reader.get_mut().write_all(format!("HTTP/1.1 {status} Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        });
        (format!("http://{address}/redirect"), rx, task)
    }
    async fn redirected_webhook(status: u16) {
        let (target, mut delivered, target_task) = http_peer(vec![(200, "{}")]).await;
        let (url, first, redirect_task) = redirect_peer(status, target).await;
        let result = post_webhook(
            &Config::default(),
            &url,
            "secret",
            "hmac",
            "hermes",
            "sender",
            "body",
            "redirect-id",
        )
        .await;
        assert!(
            result
                .as_ref()
                .unwrap_err()
                .contains(&format!("HTTP {status}")),
            "{result:?}"
        );
        assert!(first.await.unwrap().0.starts_with("POST /redirect "));
        redirect_task.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), delivered.recv())
                .await
                .is_err(),
            "signed webhook body was replayed to the redirect target"
        );
        target_task.abort();
    }
    #[tokio::test]
    async fn webhook_307_redirect_is_final_and_not_replayed() {
        redirected_webhook(307).await;
    }
    #[tokio::test]
    async fn webhook_308_redirect_is_final_and_not_replayed() {
        redirected_webhook(308).await;
    }
    #[tokio::test]
    async fn webhook_302_redirect_is_final_and_not_followed() {
        redirected_webhook(302).await;
    }
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    struct StateDir(std::path::PathBuf);
    impl StateDir {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("famulus-listen-{}", uuid::Uuid::new_v4())))
        }
    }
    impl Drop for StateDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn http_peer(
        responses: Vec<(u16, &'static str)>,
    ) -> (
        String,
        mpsc::UnboundedReceiver<(String, Vec<u8>)>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            for (status, body) in responses {
                let (stream, _) = tokio::time::timeout(Duration::from_secs(6), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                let mut reader = BufReader::new(stream);
                let mut headers = String::new();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    headers.push_str(&line);
                }
                let mut raw = vec![0; length];
                reader.read_exact(&mut raw).await.unwrap();
                tx.send((headers, raw)).unwrap();
                if status > 0 {
                    reader.get_mut().write_all(format!("HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                }
            }
        });
        (format!("http://{address}/hook"), rx, task)
    }

    #[tokio::test]
    async fn webhook_created_at_is_rfc3339_and_empty_secret_adds_no_signature() {
        let (url, mut posts, http) = http_peer(vec![(200, "{}")]).await;
        post_webhook(
            &Config::default(),
            &url,
            "",
            "hmac",
            "hermes",
            "sender",
            "body",
            "fixed-id",
        )
        .await
        .unwrap();
        let (headers, raw) = posts.recv().await.unwrap();
        http.await.unwrap();
        let payload: Value = serde_json::from_slice(&raw).unwrap();
        assert!(
            payload["message"]["created_at"].is_string(),
            "Go webhook created_at is RFC3339, not integer milliseconds"
        );
        assert!(!headers
            .to_ascii_lowercase()
            .contains("x-intercom-signature"));
        assert!(!headers.to_ascii_lowercase().contains("x-hub-signature-256"));
    }

    #[tokio::test]
    async fn webhook_retries_transient_http_errors_with_identical_body_id_and_signature() {
        let (url, mut posts, http) = http_peer(vec![
            (500, "{}"),
            (429, "{}"),
            (200, "{\"status\":\"duplicate\"}"),
        ])
        .await;
        let result = post_webhook(
            &Config::default(),
            &url,
            "secret",
            "hmac",
            "hermes",
            "sender",
            "body",
            "fixed-id",
        )
        .await;
        assert_eq!(result.unwrap(), "delivered");
        let first = posts.recv().await.unwrap();
        for _ in 0..2 {
            assert_eq!(posts.recv().await.unwrap(), first);
        }
        http.await.unwrap();
    }

    #[tokio::test]
    async fn webhook_client_errors_and_ignored_are_final_without_retry() {
        // No wall-clock bound: the peer answers once and closes, so a retry
        // (after a >=1s backoff) would end in a connect error, not `expected`.
        for (status, body, expected) in [
            (400, "{}", "HTTP 400"),
            (200, "{\"status\":\"ignored\"}", "ignored"),
        ] {
            let (url, mut posts, http) = http_peer(vec![(status, body)]).await;
            let result = post_webhook(
                &Config::default(),
                &url,
                "secret",
                "hmac",
                "hermes",
                "sender",
                "body",
                "fixed-id",
            )
            .await;
            let error = result.unwrap_err();
            assert!(
                error.contains(expected),
                "final response scheduled a retry: {error}"
            );
            assert!(posts.recv().await.is_some());
            http.await.unwrap();
            assert!(posts.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn webhook_network_failure_retries_and_generated_wire_identity_is_stable() {
        let (url, mut posts, http) = http_peer(vec![(0, ""), (200, "{}")]).await;
        post_webhook(
            &Config::default(),
            &url,
            "secret",
            "bearer",
            "hermes",
            "",
            "body",
            "",
        )
        .await
        .unwrap();
        let first = posts.recv().await.unwrap();
        assert_eq!(posts.recv().await.unwrap(), first);
        http.await.unwrap();
        let payload: Value = serde_json::from_slice(&first.1).unwrap();
        let mid = payload["message"]["id"].as_str().unwrap();
        assert!(uuid::Uuid::parse_str(mid).is_ok());
        assert!(first
            .0
            .to_ascii_lowercase()
            .contains(&format!("x-request-id: {mid}")));
        assert_eq!(payload["message"]["from"], "pi-famulus");
        assert!(payload["message"].get("from_session").is_none());
        assert!(first
            .0
            .to_ascii_lowercase()
            .contains("authorization: bearer secret"));
        assert!(!first.0.to_ascii_lowercase().contains("signature"));
        assert_eq!(webhook_timestamp(951827696123), "2000-02-29T12:34:56Z");
    }

    #[cfg(feature = "test-clock")]
    async fn wait_timer(clock: &crate::clock::Clock, label: &str) -> u64 {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(timer) = clock
                .manual()
                .unwrap()
                .status()
                .pending
                .into_iter()
                .find(|timer| timer.label == label && timer.due_in_ms > 0)
            {
                return timer.due_in_ms;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timer never armed: {label}"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    #[cfg(feature = "test-clock")]
    #[tokio::test]
    async fn manual_webhook_retry_waits_one_then_three_seconds_and_cancellation_releases_timer() {
        let clock = crate::clock::Clock::manual_for_test();
        let (url, mut posts, http) = http_peer(vec![(500, "{}"), (429, "{}"), (200, "{}")]).await;
        let timer = clock.clone();
        let task = tokio::spawn(async move {
            let endpoint = super::super::config::Endpoint {
                name: "hermes".into(),
                url,
                secret: "secret".into(),
                auth: "hmac".into(),
            };
            let message = WebhookMessage {
                id: "fixed-id",
                from: "Display label",
                reply_to: "pi/reply-target",
                body: "body",
            };
            post_webhook_message(&Config::default(), &endpoint, &message, &timer).await
        });
        let first = posts.recv().await.unwrap();
        assert_eq!(wait_timer(&clock, "intercom_webhook_retry").await, 1000);
        clock.manual().unwrap().advance(999);
        tokio::task::yield_now().await;
        assert!(posts.try_recv().is_err());
        clock.manual().unwrap().advance(1);
        assert_eq!(posts.recv().await.unwrap(), first);
        assert_eq!(wait_timer(&clock, "intercom_webhook_retry").await, 3000);
        clock.manual().unwrap().advance(2999);
        tokio::task::yield_now().await;
        assert!(posts.try_recv().is_err());
        clock.manual().unwrap().advance(1);
        assert_eq!(posts.recv().await.unwrap(), first);
        assert_eq!(task.await.unwrap().unwrap(), "delivered");
        http.await.unwrap();
        assert!(clock.manual().unwrap().status().pending.is_empty());
        let (url, mut posts, http) = http_peer(vec![(500, "{}"), (200, "{}")]).await;
        let timer = clock.clone();
        let task = tokio::spawn(async move {
            let endpoint = super::super::config::Endpoint {
                name: "hermes".into(),
                url,
                secret: String::new(),
                auth: "hmac".into(),
            };
            post_webhook_message(
                &Config::default(),
                &endpoint,
                &WebhookMessage {
                    id: "cancelled",
                    from: "sender",
                    reply_to: "",
                    body: "body",
                },
                &timer,
            )
            .await
        });
        posts.recv().await.unwrap();
        assert_eq!(wait_timer(&clock, "intercom_webhook_retry").await, 1000);
        task.abort();
        let _ = task.await;
        http.abort();
        assert!(clock.manual().unwrap().status().pending.is_empty());
    }
}

#[cfg(test)]
mod call_error_status {
    use super::status_from_call_error;

    #[test]
    fn maps_error_codes_to_send_statuses() {
        assert_eq!(
            status_from_call_error("not connected to relay"),
            "unavailable"
        );
        assert_eq!(
            status_from_call_error("unavailable: link closed"),
            "unavailable"
        );
        assert_eq!(
            status_from_call_error("unknown: link closed"),
            "unknown"
        );
        assert_eq!(
            status_from_call_error("unknown_session: missing"),
            "unknown_session"
        );
        assert_eq!(status_from_call_error("refused: remote_messages"), "refused");
        assert_eq!(status_from_call_error("ambiguous: two peers"), "ambiguous");
        assert_eq!(
            status_from_call_error("relay send outcome unknown"),
            "unknown"
        );
    }
}
