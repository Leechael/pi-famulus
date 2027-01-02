//! Generation-fenced relay link: HPKE for devices, separate signed webhook exception.
mod e2ee;
mod endpoint;
pub(super) use endpoint::{authorize_ingress, verify_ingress};
mod supervisor;
use super::{
    ingress::{Key, Lifetime, PathTaken},
    link::LinkId,
    link_rpc::{self, DirectAttempt},
    mesh::identity::{self, DeviceIdentity},
    replay::{self, Verified},
    str_field, Runtime, Shared,
};
use crate::intercom::mesh::handshake::base64_encode;
#[cfg(test)]
use crate::relay::client::ValidatedDelivery;
use crate::relay::{
    client::{Client, Slot},
    directory::{Directory, Target},
    manifest::{self, Invalid, Publisher},
    store::recipient_receipt::{Binding, Status},
    submission::{Routing, Submission},
    wire::{
        Authority, Listed, Outcome, Push, Request, LIST_OVERFLOW, OVERFLOW_REVISION, VERSION,
    },
};
#[cfg(test)]
use ring::{
    aead,
    rand::{SecureRandom, SystemRandom},
};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
pub(super) use supervisor::{start, LinkStatus};
use super::frame::transfer_time;
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::Instant,
};

#[cfg(test)]
mod tests;

/// One relay RPC.
const BUDGET: Duration = Duration::from_secs(15);
/// The longest a queued command waits to be started. With `BUDGET` after it, a
/// small send is answered within the 30s an older extension waits.
const QUEUE_WAIT: Duration = Duration::from_secs(13);
/// A command with less than this left of its wait is not started.
const START_MARGIN: Duration = Duration::from_secs(1);
/// How long a caller waits past what its started command may take, so that it
/// never gives up on an answer the link is about to report.
const ANSWER_SLACK: Duration = Duration::from_secs(1);
/// The most a queued command is given beyond its `BUDGET` while bytes move: a
/// largest frame out, and one ahead of its reply, at the minimum rate.
const TRANSFER_MOST: Duration = Duration::from_secs(64);
/// How long the relay has to answer after this machine woke up.
const WAKE_ANSWER: Duration = Duration::from_secs(5);
/// With a relay that pushes revisions, `list` anyway after this long without one.
const SILENT_DIRECTORY: Duration = Duration::from_secs(60);
type Response = Result<Value, &'static str>;

/// A queued command's turn. Whoever takes it first decides whether it was sent:
/// the link, by starting it, or its caller, by giving it up.
#[derive(Clone)]
pub(super) struct Turn {
    by: Instant,
    taken: Arc<AtomicBool>,
}

impl Turn {
    fn new() -> Self {
        Self {
            by: Instant::now() + QUEUE_WAIT,
            taken: Arc::default(),
        }
    }

    fn take(&self) -> bool {
        !self.taken.swap(true, Ordering::SeqCst)
    }

    fn start(&self) -> bool {
        Instant::now() + START_MARGIN < self.by && self.take()
    }
}

/// What became of a queued command.
enum Queued {
    Answered(Response),
    NotStarted,
    Unknown,
}

async fn queued(turn: Turn, mut result: oneshot::Receiver<Response>) -> Queued {
    let early = tokio::time::timeout_at(turn.by, &mut result).await;
    if let Ok(Ok(response)) = early {
        return Queued::Answered(response);
    }
    if turn.take() {
        return Queued::NotStarted;
    }
    if early.is_err() {
        let most = turn.by + BUDGET + TRANSFER_MOST + ANSWER_SLACK;
        if let Ok(Ok(response)) = tokio::time::timeout_at(most, result).await {
            return Queued::Answered(response);
        }
    }
    Queued::Unknown
}

#[cfg(test)]
pub(crate) struct Peer {
    pub(crate) addr: std::net::SocketAddr,
    pub(crate) pin: [u8; 32],
    pub(crate) root: Vec<u8>,
    pub(crate) device: Arc<DeviceIdentity>,
    pub(crate) credential: Vec<u8>,
    // A harness-provisioned shared fixture key, not a production key agreement.
    pub(crate) fixture_key: [u8; 32],
    /// OHTTP relay URL and streaming mode instead of the pinned WebSocket.
    pub(crate) ohttp: Option<(String, &'static str)>,
    /// The WebSocket behind a proxy instead of the pinned one.
    pub(crate) proxy: bool,
}

struct LinkConfig {
    root: Vec<u8>,
    device: Arc<DeviceIdentity>,
    credential: Vec<u8>,
}

#[derive(Clone)]
enum Crypto {
    Hpke(Arc<e2ee::Keys>),
    #[cfg(test)]
    Fixture([u8; 32]),
}

#[derive(Clone)]
pub(super) struct Handle {
    config: Arc<LinkConfig>,
    crypto: Crypto,
    directory: Arc<Mutex<Directory>>,
    published: Arc<Mutex<Option<Published>>>,
    listing: Arc<Mutex<Listing>>,
    identity_stamp: identity::MeshStamp,
    scope: String,
    generation: u64,
    commands: mpsc::Sender<Command>,
}

/// What the relay last listed on this connection.
#[derive(Default)]
struct Listing {
    rows: Vec<Listed>,
    /// Names `rows` to a relay that keeps revisions; empty until it sent one.
    revision: String,
    /// The relay refused to list the directory: `rows` is what it last did.
    overflow: bool,
    /// A pushed revision not yet acted on.
    pushed: Option<String>,
    push_at: Option<tokio::time::Instant>,
    listed_at: Option<tokio::time::Instant>,
}

const OVERFLOW_STATUS: &str = "relay directory too large; using the last verified one";

struct Published {
    rows: Vec<manifest::Row>,
    expires: u64,
}

enum Command {
    Endpoint {
        target: Box<Target>,
        origin: String,
        mid: String,
        body: String,
        turn: Turn,
        result: oneshot::Sender<Response>,
    },
    /// Keep the link busy until told, as a large send would.
    #[cfg(test)]
    Stall(oneshot::Receiver<()>),
    #[cfg(test)]
    Refresh(oneshot::Sender<Result<(), Invalid>>),
    Send {
        target: Box<Target>,
        routing: Box<Routing>,
        body: String,
        turn: Turn,
        result: oneshot::Sender<Response>,
    },
}

#[cfg(test)]
pub(crate) struct Running {
    handle: Handle,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

#[cfg(test)]
impl Running {
    /// Hold up the commands queued after this one until the sender is used.
    pub(crate) fn stall(&self) -> oneshot::Sender<()> {
        let (done, until) = oneshot::channel();
        assert!(self.handle.commands.try_send(Command::Stall(until)).is_ok());
        done
    }

    pub(crate) async fn refresh(&self) -> Result<(), Invalid> {
        let (tx, rx) = oneshot::channel();
        self.handle
            .commands
            .try_send(Command::Refresh(tx))
            .map_err(|_| Invalid)?;
        tokio::time::timeout(BUDGET, rx)
            .await
            .map_err(|_| Invalid)?
            .map_err(|_| Invalid)?
    }

    pub(crate) async fn stop(self) {
        self.stop.send_replace(true);
        let _ = self.task.await;
    }
}

#[cfg(test)]
pub(crate) async fn attach(rt: &Shared, peer: Arc<Peer>) -> Result<Running, Invalid> {
    let dir = rt.cfg.state_dir.join("mesh");
    let stamp = identity::mesh_stamp(&rt.cfg.state_dir);
    rt.with_ingress(|_| ()).map_err(|_| Invalid)?;
    let directory = Directory::open(&peer.root, &dir, Vec::new())?;
    let (commands, inbox) = mpsc::channel(8);
    let scope = format!(
        "{}@{}/{}/{}",
        base64_encode(&peer.pin),
        peer.addr,
        identity::fingerprint(&peer.root),
        identity::fingerprint(peer.device.spki())
    );
    let crypto = Crypto::Fixture(peer.fixture_key);
    let config = Arc::new(LinkConfig {
        root: peer.root.clone(),
        device: peer.device.clone(),
        credential: peer.credential.clone(),
    });
    let handle = {
        let mut state = rt.state.lock().unwrap();
        let ingress = &mut state.incoming.replay;
        if ingress.relay.is_some() || ingress.relay_admitting {
            return Err(Invalid);
        }
        ingress.relay_admitting = true;
        ingress.relay_generation += 1;
        Handle {
            scope,
            generation: ingress.relay_generation,
            config,
            crypto,
            directory: Arc::new(Mutex::new(directory)),
            published: Default::default(),
            listing: Default::default(),
            identity_stamp: stamp,
            commands,
        }
    };
    // A dropped attach must not strand the admission slot.
    struct Admitting<'a>(&'a Runtime);
    impl Drop for Admitting<'_> {
        fn drop(&mut self) {
            self.0.state.lock().unwrap().incoming.replay.relay_admitting = false;
        }
    }
    let admission = Admitting(rt);
    let p = &handle.config;
    let mut client = match &peer.ohttp {
        None if peer.proxy => Client::dial_proxy_plain(
            peer.addr,
            peer.pin,
            &p.root,
            &p.device,
            &p.credential,
            &peer.addr.to_string(),
        )
        .await
        .map_err(|_| Invalid)?,
        None => Client::connect(peer.addr, peer.pin, &p.root, &p.device, &p.credential).await?,
        Some((hop, streaming)) => {
            let url = format!("http://{}/relay/v2", peer.addr);
            Client::dial_ohttp_for_test(
                &reqwest::Url::parse(&url).map_err(|_| Invalid)?,
                peer.pin,
                &p.root,
                p.device.clone(),
                &p.credential,
                false,
                hop,
                None,
                streaming,
            )
            .await
            .map_err(|_| Invalid)?
        }
    };
    flow(&mut client).await?;
    publish(rt, &handle, &mut client).await?;
    list(rt, &handle, &mut client).await?;
    if !handle.active_config(rt) {
        return Err(Invalid);
    }
    rt.state.lock().unwrap().incoming.replay.relay = Some(handle.clone());
    report_overflow(rt, &handle);
    drop(admission);
    let (stop, stopped) = watch::channel(false);
    let task = tokio::spawn(drive(rt.clone(), handle.clone(), client, inbox, stopped));
    Ok(Running { handle, stop, task })
}

async fn agent_rows(rt: &Runtime) -> Vec<manifest::Row> {
    rt
        .directory_with_routes()
        .await
        .0
        .into_iter()
        .filter(|row| rt.local_agent(row) && replay::valid_device_session(str_field(row, "id")))
        .map(|row| manifest::Row {
            id: str_field(&row, "id").into(),
            harness: str_field(&row, "harness").into(),
            name: row["name"].as_str().map(str::to_owned),
            cwd: row["cwd"].as_str().map(str::to_owned),
            plaintext: None,
            endpoint: None,
        })
        .collect()
}

fn snapshot(rt: &Runtime, handle: &Handle, mut rows: Vec<manifest::Row>) -> Result<(Request, u64), Invalid> {
    let now = e2ee::local_now(rt)?;
    let p = &handle.config;
    let member = manifest::member(&p.root, p.credential.clone(), now)?;
    rows.extend(super::endpoints::relay_rows(rt, p.device.spki(), &member.machine)?);
    let publisher = Publisher {
        state: &rt.cfg.state_dir.join("mesh"),
        root: &p.root,
        device: &p.device,
        credential: &p.credential,
    };
    if !handle.active_config(rt) {
        return Err(Invalid);
    }
    let (manifest, expires) = match &handle.crypto {
        Crypto::Hpke(keys) => {
            let announcement = keys.publish(p, now)?;
            let expires = super::prekey::verify_announcement(&p.root, &announcement, now)
                .map_err(|_| Invalid)?.not_after_ms();
            (publisher.publish_e2ee(now, rows, &announcement)?, expires)
        }
        #[cfg(test)]
        Crypto::Fixture(_) => {
            let expires = member.evidence.not_after_ms;
            (publisher.publish(now, expires, rows, None)?, expires)
        }
    };
    Ok((Request::Snapshot {
        v: VERSION,
        id: rpc_id(),
        member: base64_encode(&p.credential),
        manifest: base64_encode(&manifest),
    }, expires))
}

async fn call(client: &mut Client, request: Request) -> Result<Outcome, Invalid> {
    timed(client, request, Instant::now() + BUDGET, None).await
}

/// `call` for a send, whose frame may take longer than a reply's wait.
async fn call_send(client: &mut Client, request: Request) -> Result<Outcome, Invalid> {
    let deadline = Instant::now() + BUDGET;
    timed(client, request, deadline, Some(deadline + TRANSFER_MOST)).await
}

/// An RPC has until `deadline`, and the transfer time of what it sends and of
/// what arrives meanwhile: its reply waits behind any frame the relay is
/// writing. With nothing arriving, the deadline stands.
async fn timed(
    client: &mut Client,
    request: Request,
    deadline: Instant,
    most: Option<Instant>,
) -> Result<Outcome, Invalid> {
    let sent = serde_json::to_vec(&request).map_err(|_| Invalid)?.len();
    let inbound = client.inbound();
    let before = inbound.load(Ordering::Relaxed);
    let until = |moved: usize| {
        let until = deadline + transfer_time(moved);
        most.map_or(until, |most| until.min(most))
    };
    let mut expires = until(sent);
    let reply = client.call(request);
    tokio::pin!(reply);
    loop {
        tokio::select! {
            biased;
            reply = &mut reply => return reply,
            _ = tokio::time::sleep_until(expires) => {
                let later = until(sent + (inbound.load(Ordering::Relaxed) - before) as usize);
                if later <= expires {
                    return Err(Invalid);
                }
                expires = later;
            }
        }
    }
}

/// Tells the relay what this connection can take, when that has changed.
async fn flow(client: &mut Client) -> Result<(), Invalid> {
    let Some(request) = client.flow_update() else {
        return Ok(());
    };
    match call(client, request).await? {
        Outcome::FlowAck {} => Ok(()),
        _ => Err(Invalid),
    }
}

async fn list(rt: &Shared, handle: &Handle, client: &mut Client) -> Result<(), Invalid> {
    list_within(rt, handle, client, BUDGET).await
}

async fn list_within(
    rt: &Shared,
    handle: &Handle,
    client: &mut Client,
    within: Duration,
) -> Result<(), Invalid> {
    if !handle.active_config(rt) {
        return Err(Invalid);
    }
    let features = client.features();
    let revision = features
        .directory_revision
        .then(|| handle.listing.lock().unwrap().revision.clone());
    let outcome = timed(
        client,
        Request::List {
            v: VERSION,
            id: rpc_id(),
            revision,
            watch: features.directory_push,
        },
        Instant::now() + within,
        None,
    )
    .await?;
    {
        let mut listing = handle.listing.lock().unwrap();
        match outcome {
            Outcome::List { manifests, revision } => {
                listing.rows = manifests;
                listing.revision = revision.unwrap_or_default();
                listing.overflow = false;
            }
            Outcome::ListUnchanged {} => listing.overflow = false,
            // Reconnecting would meet the same refusal, over and over.
            Outcome::Error { code, message }
                if code == "unavailable" && message == LIST_OVERFLOW =>
            {
                listing.overflow = true;
            }
            _ => return Err(Invalid),
        }
        listing.listed_at = Some(tokio::time::Instant::now());
    }
    report_overflow(rt, handle);
    verify(rt, handle).await
}

/// Verifies the directory held, whether or not it was just listed, so that
/// expiry applies to it as time passes.
async fn verify(rt: &Shared, handle: &Handle) -> Result<(), Invalid> {
    let manifests = handle.listing.lock().unwrap().rows.clone();
    let now = observed_now(rt).await?;
    let directory = handle.directory.clone();
    tokio::task::spawn_blocking(move || directory.lock().unwrap().refresh(manifests, now))
        .await.map_err(|_| Invalid)?
}

/// The refresh tick's part in the directory. A relay that pushes revisions is
/// only listed when silent; any other is listed every time. So is every relay
/// over OHTTP, where nothing else would show within `BUDGET` that it is gone.
async fn tick_directory(rt: &Shared, handle: &Handle, client: &mut Client) -> Result<(), Invalid> {
    if !client.features().directory_push || client.is_ohttp() {
        return list(rt, handle, client).await;
    }
    let due = {
        let listing = handle.listing.lock().unwrap();
        listing
            .push_at
            .max(listing.listed_at)
            .is_none_or(|at| at.elapsed() >= SILENT_DIRECTORY)
    };
    if due {
        list(rt, handle, client).await?;
    } else {
        verify(rt, handle).await?;
    }
    probe(client, BUDGET).await
}

/// Asks for a sign of life; `drive` gives up on the link if none comes.
async fn probe(client: &mut Client, within: Duration) -> Result<(), Invalid> {
    tokio::time::timeout(within, client.probe(within))
        .await
        .map_err(|_| Invalid)?
}

/// Lists if the last push names something other than what is held.
async fn follow_directory(
    rt: &Shared,
    handle: &Handle,
    client: &mut Client,
) -> Result<(), Invalid> {
    let stale = {
        let mut listing = handle.listing.lock().unwrap();
        match listing.pushed.take() {
            None => false,
            // Any directory at all, also the one still held, ends an overflow.
            Some(pushed) if listing.overflow => pushed != OVERFLOW_REVISION,
            Some(pushed) => pushed != listing.revision,
        }
    };
    if stale {
        list(rt, handle, client).await?;
    }
    Ok(())
}

/// Shows an overflow in the link status of the registered connection. A new one
/// reports it once it is registered.
fn report_overflow(rt: &Runtime, handle: &Handle) {
    let overflow = handle.listing.lock().unwrap().overflow;
    let mut state = rt.state.lock().unwrap();
    let replay = &mut state.incoming.replay;
    if replay.relay.as_ref().is_none_or(|live| live.generation != handle.generation) {
        return;
    }
    if overflow {
        replay.relay_status.reason = OVERFLOW_STATUS;
    } else if replay.relay_status.reason == OVERFLOW_STATUS {
        replay.relay_status.reason = "";
    }
}

async fn drive(
    rt: Shared,
    handle: Handle,
    mut client: Client,
    mut inbox: mpsc::Receiver<Command>,
    mut stopped: watch::Receiver<bool>,
) {
    let mut maintenance = tokio::time::interval(Duration::from_millis(100));
    let mut receipt_due = Some(0); // Reconnect rediscovers durable work.
    let mut refresh = tokio::time::interval(Duration::from_secs(3));
    refresh.tick().await;
    maintenance.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let (deliveries, mut delivery_failed) = relay_lanes(&rt, &handle);
    let settled = client.settled();
    let mut posts = tokio::task::JoinSet::<(_, endpoint::Finish)>::new();
    let mut endpoint_poll = tokio::time::interval(Duration::from_millis(250));
    endpoint_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut rtt_seq: u64 = 0;
    let mut rtt_probe = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_millis(500),
        Duration::from_secs(10),
    );
    rtt_probe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut stop = rt.stop.subscribe();
    let mut closing = rt.closing.subscribe();
    let mut changed = rt.state.lock().unwrap().mesh.wake.clone();
    let mut wake_epoch = rt.state.lock().unwrap().mesh.wake_epoch;
    // Cancellation drops the single client/writer and all pending RPCs before
    // the registration is cleared. Another generation cannot attach earlier.
    let run = async {
        loop {
            if !handle.active_config(&rt) {
                break;
            }
            let woke = rt.state.lock().unwrap().mesh.wake_epoch;
            if woke != wake_epoch {
                wake_epoch = woke;
                // The same probe as at each refresh, with less patience. HTTP
                // has none, so there a list asks.
                if client.is_ohttp() {
                    list_within(&rt, &handle, &mut client, WAKE_ANSWER).await?;
                } else {
                    probe(&mut client, WAKE_ANSWER).await?;
                }
            }
            let unheard = client.probe_deadline();
            tokio::select! {
                _ = tokio::time::sleep_until(unheard.unwrap_or_else(tokio::time::Instant::now)),
                    if unheard.is_some() =>
                {
                    if client.probe_expired() {
                        return Err(Invalid);
                    }
                }
                item = inbox.recv() => match item {
                    #[cfg(test)]
                    Some(Command::Stall(done)) => {
                        let _ = done.await;
                        refresh.reset();
                    }
                    #[cfg(test)]
                    Some(Command::Refresh(reply)) => {
                        let result = list(&rt, &handle, &mut client).await;
                        let lost = result.is_err();
                        let _ = reply.send(result);
                        if lost { return Err(Invalid); }
                    }
                    Some(Command::Endpoint {target,origin,mid,body,turn,result}) => {
                        // Too old to start: the caller sees `result` go.
                        if !result.is_closed() && turn.start() {
                            let ans = endpoint::submit(&rt,&handle,&mut client,*target,&origin,mid,body).await;
                            let _ = result.send(ans?);
                        }
                    }
                    Some(Command::Send {target,routing,body,turn,result}) => {
                        if !result.is_closed() && turn.start() {
                            let ans = submit(&rt,&handle,&mut client,*target,*routing,&body).await;
                            let _ = result.send(ans?);
                        }
                    }
                    None => break,
                },
                push = client.next_event() => match push? {
                    Some((Push::Deliver(deliver), slot)) => {
                        enqueue_relay_delivery(&deliveries, deliver, slot)?
                    }
                    Some((Push::Receipt(receipt), _)) => project(&rt, &handle, receipt).await,
                    Some((Push::Directory(push), _)) => {
                        let mut listing = handle.listing.lock().unwrap();
                        listing.pushed = Some(push.revision);
                        listing.push_at = Some(tokio::time::Instant::now());
                    }
                    Some((Push::AuthorityRequest(req), _)) => {
                        handle_authority_request(&rt, &mut client, req).await?;
                    }
                    None => {}
                },
                failed = delivery_failed.recv() => relay_delivery_failed(failed)?,
                _ = settled.notified() => {}
                done = posts.join_next(), if !posts.is_empty() => {
                    let (claim, finish) = done.ok_or(Invalid)?.map_err(|_| Invalid)?;
                    let (receipt, unknown) = finish.parts();
                    if !matches!(
                        call(&mut client, Request::EndpointFinish {
                            v: VERSION, id: rpc_id(), claim, receipt, unknown,
                        }).await?,
                        Outcome::EndpointFinished {}
                    ) {
                        return Err(Invalid);
                    }
                }
                _ = endpoint_poll.tick(), if matches!(&handle.crypto, Crypto::Hpke(_)) => {
                    endpoint::poll_receipt(&rt, &handle, &mut client).await?;
                    if posts.is_empty() && rt.cfg.endpoints.iter().any(|ep| ep.relay_plaintext)
                        && rt.cfg.remote_messages != "refuse" {
                        endpoint::claim(&rt, &handle, &mut client, &mut posts).await?;
                    }
                }
                _ = rt.persistence.receipts.notified() => receipt_due = Some(0),
                _ = maintenance.tick(), if receipt_due.is_some() => {
                    if receipt_due.is_some_and(|due| due <= rt.clock.now_ms()) {
                        receipt_due = flush(&rt, &handle, &mut client).await?;
                    }
                }
                _ = refresh.tick() => {
                    if matches!(&handle.crypto, Crypto::Hpke(_)) {
                        publish(&rt, &handle, &mut client).await?;
                    }
                    tick_directory(&rt,&handle,&mut client).await?;
                    let mesh_dir = rt.cfg.state_dir.join("mesh");
                    if identity::renewal_due(&handle.config.credential, rt.clock.now_ms())
                        .unwrap_or(false)
                    {
                        if identity::root_key_present(&mesh_dir) {
                            let now = rt.clock.now_ms();
                            let dir = mesh_dir.clone();
                            let root_spki = handle.config.root.clone();
                            let device_spki = handle.config.device.spki().to_vec();
                            let pres = handle.config.credential.clone();
                            let renewed = tokio::task::spawn_blocking(move || {
                                let mut root = identity::RootAuthority::load(&dir).ok()?;
                                let cred = root
                                    .renew(
                                        &pres,
                                        &device_spki,
                                        now,
                                        crate::intercom::mesh::commands::DEFAULT_MEMBER_VALIDITY_MS,
                                    )
                                    .ok()?;
                                identity::install_own_member(
                                    &dir,
                                    &root_spki,
                                    &device_spki,
                                    cred.as_bytes(),
                                    now,
                                    0,
                                )
                                .ok()
                            })
                            .await
                            .ok()
                            .flatten();
                            if renewed.is_some() {
                                return Err(Invalid);
                            }
                        } else if let Ok(Outcome::Renewed { member }) = call(
                            &mut client,
                            Request::RenewMember {
                                v: VERSION,
                                id: rpc_id(),
                            },
                        )
                        .await
                        {
                            if let Ok(bytes) = manifest::strict_base64(&member) {
                                let now = rt.clock.now_ms();
                                if identity::install_own_member(
                                    &mesh_dir,
                                    &handle.config.root,
                                    handle.config.device.spki(),
                                    &bytes,
                                    now,
                                    0,
                                )
                                .is_ok()
                                {
                                    return Err(Invalid);
                                }
                            }
                        }
                    }
                },
                _ = rtt_probe.tick() => {
                    rtt_seq = rtt_seq.wrapping_add(1);
                    tokio::time::timeout(BUDGET, client.send_ping(rtt_seq))
                        .await
                        .map_err(|_| Invalid)??;
                }
                _ = changed.notified() => {
                    // After a wake, ask first (above); the refresh publishes.
                    if rt.state.lock().unwrap().mesh.wake_epoch == wake_epoch {
                        publish(&rt, &handle, &mut client).await?;
                    }
                    changed = rt.state.lock().unwrap().mesh.wake.clone();
                }
            }
            follow_directory(&rt, &handle, &mut client).await?;
            flow(&mut client).await?;
            if let Some(rtt) = client.take_rtt_ms() {
                rt.state.lock().unwrap().incoming.replay.relay_status.rtt_ms = Some(rtt);
            }
        }
        Ok::<(), Invalid>(())
    };
    tokio::select! { biased; _ = stopped.changed() => {}, _ = stop.changed() => {}, _ = closing.changed() => {}, _ = run => {} }
    drop(inbox);
    // A lost or unfinished RPC leaves unsent rows in SQLite for reconnect.
    if *stop.borrow() || *closing.borrow() {
        let _ = tokio::time::timeout(
            Duration::from_millis(250),
            flush(&rt, &handle, &mut client),
        ).await;
    }
    // Release server-side delivery claims before waiting for local side
    // effects to settle. The supervisor reconnects only after this drain.
    drop(client);
    deliveries.shutdown().await;
    drain_posts(&mut posts).await;
    let mut state = rt.state.lock().unwrap();
    if state
        .incoming
        .replay
        .relay
        .as_ref()
        .is_some_and(|h| h.generation == handle.generation)
    {
        state.incoming.replay.relay = None;
        state.incoming.replay.relay_status.rtt_ms = None;
    }
}

async fn handle_authority_request(
    rt: &Shared,
    client: &mut Client,
    req: crate::relay::wire::AuthorityRequest,
) -> Result<(), Invalid> {
    let dir = rt.cfg.state_dir.join("mesh");
    let now = rt.clock.now_ms();
    let kind = req.kind.clone();
    let device_spki_b64 = req.device_spki.clone();
    let presentation_b64 = req.presentation.clone();
    let res = tokio::task::spawn_blocking(move || -> Result<String, String> {
        let device_spki = manifest::strict_base64(&device_spki_b64)
            .map_err(|_| "invalid device_spki".to_string())?;
        let pres = manifest::strict_base64(&presentation_b64)
            .map_err(|_| "invalid presentation".to_string())?;
        let mut root = identity::RootAuthority::load(&dir).map_err(|e| e.to_string())?;
        let member = match kind.as_str() {
            "first" | "admit_first" => root.admit_first(
                &pres,
                &device_spki,
                now,
                crate::intercom::mesh::commands::DEFAULT_MEMBER_VALIDITY_MS,
            ),
            "renew" => root.renew(
                &pres,
                &device_spki,
                now,
                crate::intercom::mesh::commands::DEFAULT_MEMBER_VALIDITY_MS,
            ),
            _ => return Err("unsupported authority request".into()),
        }
        .map_err(|e| e.to_string())?;
        Ok(base64_encode(member.as_bytes()))
    })
    .await
    .unwrap_or_else(|_| Err("authority worker failed".into()));

    let (member, error) = match res {
        Ok(m) => (Some(m), None),
        Err(e) => (None, Some(e)),
    };
    let _ = call(
        client,
        Request::AuthorityReply {
            v: VERSION,
            id: rpc_id(),
            request_id: req.request_id,
            member,
            error,
        },
    )
    .await?;
    Ok(())
}

async fn drain_posts<T: 'static>(posts: &mut tokio::task::JoinSet<T>) {
    if tokio::time::timeout(Duration::from_secs(11), async {
        while posts.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        // HTTP requests own a 10s timeout. If that boundary regresses, keep
        // the side effect alive without holding reconnect teardown forever.
        posts.detach_all();
    }
}

fn log_relay_rejection(deliver: &crate::relay::wire::Deliver, reason: &str) {
    let bounded = |s: &str| s.chars().take(128).collect::<String>();
    eprintln!(
        "intercom: rejected relay delivery: {reason}; unverified origin={:?} message_id={:?} target={:?}",
        bounded(&deliver.origin_device_id),
        bounded(&deliver.routing.message_id),
        bounded(&deliver.routing.to_session),
    );
}

/// The slot keeps the delivery in the client's receive window until its worker
/// has settled it.
type LaneItem = (crate::relay::wire::Deliver, Slot);

fn enqueue_relay_delivery(
    deliveries: &super::delivery::Lanes<LaneItem>,
    deliver: crate::relay::wire::Deliver,
    slot: Slot,
) -> Result<(), Invalid> {
    let target = deliver.routing.to_session.clone();
    deliveries
        .push(&target, (deliver, slot))
        .map_err(|(deliver, _)| {
            log_relay_rejection(
                &deliver,
                "delivery lane full; reconnecting to release claim",
            );
            Invalid
        })
}

fn relay_delivery_failed(failed: Option<()>) -> Result<(), Invalid> {
    // A closed notifier means its lane workers disappeared with the same
    // connection generation; either case requires claim release by reconnect.
    let _ = failed;
    Err(Invalid)
}

fn relay_lanes(
    rt: &Shared,
    handle: &Handle,
) -> (super::delivery::Lanes<LaneItem>, mpsc::Receiver<()>) {
    let rt = rt.clone();
    let handle = handle.clone();
    let (failed, failures) = mpsc::channel(1);
    // Set once a delivery of this connection is left to be retried: one written
    // after it would arrive first.
    let stopped = Arc::new(AtomicBool::new(false));
    let lanes = super::delivery::session_lanes(
        |(deliver, _)| serde_json::to_vec(deliver).map_or(usize::MAX, |bytes| bytes.len()),
        Arc::new(move |(deliver, slot)| {
            let rt = rt.clone();
            let handle = handle.clone();
            let failed = failed.clone();
            let stopped = stopped.clone();
            Box::pin(async move {
                let _slot = slot;
                // The relay keeps it, and delivers it after the retried one.
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                // No reservation until a worker takes the item. Full or
                // abandoned queues leave relay ciphertext eligible to retry.
                if !handle.active_config(&rt) {
                    log_relay_rejection(&deliver, "relay configuration changed");
                    return;
                }
                let validated = match &handle.crypto {
                    Crypto::Hpke(keys) => e2ee::validate(&rt, &handle, keys, &deliver).await,
                    #[cfg(test)]
                    Crypto::Fixture(key) => validate_fixture(&rt, &handle, key, deliver.clone())
                        .map_err(e2ee::Refusal::from),
                };
                // Why the relay has to keep it and deliver it again, if it does.
                let retry = match validated {
                    Ok((verified, label, frame, local_origin_collision)) => {
                        if local_origin_collision {
                            rt.settle_replay_rejection(
                                &verified,
                                str_field(&frame, "session_id"),
                                "refused",
                            )
                            .await;
                            None
                        } else {
                            (rt.inject_replay(verified, &label, &frame).await
                                == replay::InjectionOutcome::RetryableNoWrite)
                                .then_some("local injection did not write")
                        }
                    }
                    Err(e2ee::Refusal::Local) => Some("local storage failed while opening"),
                    Err(e2ee::Refusal::Invalid) => {
                        log_relay_rejection(&deliver, "validation or replay gate");
                        None
                    }
                };
                if let Some(reason) = retry {
                    log_relay_rejection(
                        &deliver,
                        &format!("{reason}; reconnecting to release claim"),
                    );
                    stopped.store(true, Ordering::SeqCst);
                    let _ = failed.try_send(());
                }
            })
        }),
        Arc::new(|_| {}),
    );
    (lanes, failures)
}

async fn publish(rt: &Shared, h: &Handle, client: &mut Client) -> Result<(), Invalid> {
    let now = observed_now(rt).await?;
    let rows = agent_rows(rt).await;
    // Config (including endpoint opt-ins) and credentials are immutable for
    // this handle. A new connection forces publication; a live one needs
    // another sequence only for different rows or an expired prekey.
    if h.published.lock().unwrap().as_ref()
        .is_some_and(|p| now < p.expires && p.rows == rows)
    {
        return Ok(());
    }
    let (rt_owned, h_owned, snapshot_rows) = (rt.clone(), h.clone(), rows.clone());
    let (request, expires) = tokio::task::spawn_blocking(move || snapshot(&rt_owned, &h_owned, snapshot_rows))
        .await.map_err(|_| Invalid)??;
    if !h.active_config(rt) || !matches!(call(client, request).await?, Outcome::Snapshot { .. }) {
        return Err(Invalid);
    }
    *h.published.lock().unwrap() = Some(Published { rows, expires });
    Ok(())
}

async fn observed_now(rt: &Shared) -> Result<u64, Invalid> {
    persistence_io(rt, |db, now| db.observed_now(now)).await
}

impl Handle {
    fn peer_permission(
        &self,
        rt: &Runtime,
        spki: &[u8],
    ) -> Result<bool, identity::IdentityError> {
        identity::RootAuthority::relay_peer_permission(
            &rt.cfg.state_dir.join("mesh"),
            &self.config.root,
            spki,
        )
    }

    fn permits_peer(&self, rt: &Runtime, spki: &[u8]) -> bool {
        self.peer_permission(rt, spki).unwrap_or(false)
    }

    fn resolve_target(&self, rt: &Runtime, query: &str, now: u64) -> Result<Option<Target>, &'static str> {
        let Ok(target) = self.directory.lock().unwrap().resolve(query, now) else {
            return Ok(None);
        };
        if !self.permits_peer(rt, target.spki()) {
            return Err("relay target revoked or local authority unavailable");
        }
        Ok(Some(target))
    }

    fn active_config(&self, rt: &Runtime) -> bool {
        !*rt.closing.borrow() && !*rt.stop.borrow() && self.same_identity(rt)
    }

    fn same_identity(&self, rt: &Runtime) -> bool {
        self.identity_stamp == identity::mesh_stamp(&rt.cfg.state_dir)
    }
}

async fn submit(
    rt: &Runtime,
    h: &Handle,
    client: &mut Client,
    target: Target,
    routing: Routing,
    body: &str,
) -> Result<Response, Invalid> {
    let p = &h.config;
    let now = e2ee::local_now(rt)?;
    if target.endpoint().is_some() || !h.active_config(rt) || !h.permits_peer(rt, target.spki()) || !h.directory.lock().unwrap().still_pinned(&target, now) {
        return Ok(Err("verified relay route expired or changed"));
    }
    let sub = match &h.crypto {
        Crypto::Hpke(_) => {
            let Ok(boxed) = e2ee::seal(p, &target, &routing, body, now) else {
                return Ok(Err(
                    "EncryptionRequired: no usable verified recipient prekey or invalid envelope",
                ));
            };
            Submission::sign(
                &p.root,
                &p.device,
                &p.credential,
                routing.clone(),
                boxed.as_bytes(),
            )
        }
        #[cfg(test)]
        Crypto::Fixture(key) => {
            let boxed = fixture_seal(key, body.as_bytes())?;
            Submission::sign(&p.root, &p.device, &p.credential, routing.clone(), &boxed)
        }
    };
    let Ok(sub) = sub else {
        return Ok(Err("relay envelope exceeds frame budget"));
    };
    let envelope = manifest::strict_base64(&sub.opaque)?;
    let binding = Binding {
        root: identity::fingerprint(&p.root),
        origin_device_id: identity::fingerprint(p.device.spki()),
        recipient_device_id: target.device().into(),
        to_session: target.session().into(),
        message_id: routing.message_id.clone(),
        envelope_commitment: manifest::digest(&envelope),
    };
    rt.with_ingress(|ledger| {
        ledger.submit(
            &h.scope,
            &binding,
            target.spki(),
            routing.expires_at_ms,
            &envelope,
        )
    })
    .map_err(|_| Invalid)?
    .map_err(|_| Invalid)?;
    let outcome = call_send(
        client,
        Request::Send {
            v: VERSION,
            id: rpc_id(),
            submission: sub,
        },
    )
    .await?;
    match outcome {
        Outcome::Accepted {
            message_id, status, ..
        } if message_id == routing.message_id => {
            Ok(Ok(json!({"message_id":message_id,"status":status,"authority":"relay"})))
        }
        Outcome::Error { code, .. } => {
            let code = match code.as_str() {
                "not_found" => "not_found",
                "invalid_argument" => "invalid_argument",
                _ => "unavailable",
            };
            Ok(Ok(
                json!({"message_id":routing.message_id,"error":"relay refused submission","status":code}),
            ))
        }
        _ => Err(Invalid),
    }
}

#[cfg(test)]
fn validate_fixture(
    rt: &Runtime,
    h: &Handle,
    fixture_key: &[u8; 32],
    deliver: crate::relay::wire::Deliver,
) -> Result<(Verified, String, Value, bool), Invalid> {
    let target = deliver.routing.to_session.clone();
    if !replay::valid_device_session(&target) {
        return Err(Invalid);
    }
    let p = &h.config;
    let now = rt.clock.now_ms();
    let d = ValidatedDelivery::verify(deliver, &p.root, &p.device, &target, now)?;
    let binding = d.binding(&p.root);
    let member = manifest::member(&p.root, d.member, now)?;
    let r = d.routing;
    let from = r.from_session.as_deref().unwrap_or_default();
    let reply = r.reply_to.as_deref().unwrap_or_default();
    if [from, reply]
        .into_iter()
        .any(|s| !s.is_empty() && !replay::valid_device_session(s))
    {
        return Err(Invalid);
    }
    let body = fixture_open(fixture_key, d.fixture_bytes)?;
    let verified = Verified {
        key: Key {
            root: binding.root,
            origin: d.origin,
            id: r.message_id,
        },
        path: PathTaken::Relay {
            scope: h.scope.clone(),
            generation: h.generation,
            recipient: binding.recipient_device_id,
            commitment: binding.envelope_commitment,
        },
        lifetime: Lifetime {
            created_at_ms: r.created_at_ms,
            expires_at_ms: r.expires_at_ms,
        },
    };
    Ok((
        verified,
        member.machine,
        json!({"session_id":target,"from":from,"reply_to":reply,"from_mode":r.from_mode,"body":body}),
        false,
    ))
}

async fn project(rt: &Runtime, h: &Handle, r: crate::relay::wire::ReceiptPush) {
    if !h.active_config(rt) {
        return;
    }
    let Ok(Ok(Some((binding, spki)))) =
        rt.with_ingress(|db| db.submission(&h.scope, &r.message_id, rt.clock.now_ms()))
    else {
        return;
    };
    if !h.permits_peer(rt, &spki) {
        return;
    }
    match (r.authority, r.proof) {
        (Authority::Recipient, Some(proof))
            if manifest::strict_base64(&proof)
                .is_ok_and(|proof| binding.verify(&spki, &r.status, &proof).is_ok()) =>
        {
            if !matches!(
                rt.with_ingress(|db| db.settle_submission(
                    &h.scope,
                    &r.message_id,
                    &r.status,
                    rt.clock.now_ms()
                )),
                Ok(Ok(true))
            ) {
                return;
            }
            let route = {
                let state = rt.state.lock().unwrap();
                state
                    .messages
                    .get(&r.message_id)
                    .filter(|delivery| {
                        delivery.outbound_link.is_none() && delivery.target == binding.to_session
                    })
                    .map(|delivery| (state.active(&r.message_id), delivery.token.clone()))
            };
            if let Some((active, token)) = route {
                if active {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(5),
                        rt.receipt(&r.message_id, &binding.to_session, &r.status),
                    )
                    .await;
                } else {
                    // CLI and Codex origins have no receipt push session. The
                    // verified recipient proof still advances their status.
                    if let Some(delivery) = rt
                        .state
                        .lock()
                        .unwrap()
                        .messages
                        .get_mut(&r.message_id)
                        .filter(|delivery| {
                            Arc::ptr_eq(&delivery.token, &token)
                                && delivery.outbound_link.is_none()
                                && delivery.target == binding.to_session
                        })
                    {
                        delivery.consider(&r.status, true, rt.clock.now_ms());
                    }
                }
            }
        }
        _ => {}
    }
}

pub(super) fn queue_receipt(
    rt: &Runtime,
    key: &Key,
    target: &str,
    path: &PathTaken,
    boundary: u64,
    status: &str,
) {
    if !matches!(status, "delivered" | "read" | "refused") {
        return;
    }
    let _ = rt.with_ingress(|ledger| {
        ledger.queue(key, target, path, boundary, status, rt.clock.now_ms())
    });
}

async fn persistence_io<T: Send + 'static>(
    rt: &Shared,
    f: impl FnOnce(&mut super::ingress::Ledger, u64) -> Result<T, super::ingress::Unavailable>
        + Send + 'static,
) -> Result<T, Invalid> {
    let rt = rt.clone();
    tokio::task::spawn_blocking(move || rt.with_ingress(|db| f(db, rt.clock.now_ms())))
        .await
        .map_err(|_| Invalid)?
        .map_err(|_| Invalid)?
        .map_err(|_| Invalid)
}

async fn flush(rt: &Shared, h: &Handle, client: &mut Client) -> Result<Option<u64>, Invalid> {
    let scope = h.scope.clone();
    let items = persistence_io(rt, move |db, now| db.receipts(&scope, now)).await?;
    for receipt in items {
        if !h.same_identity(rt) {
            return Err(Invalid);
        }
        let (
            key,
            target,
            PathTaken::Relay {
                recipient,
                commitment,
                ..
            },
        ) = &receipt.route
        else {
            return Err(Invalid);
        };
        let status = match receipt.status.as_str() {
            "read" => Status::Read,
            "refused" => Status::Refused,
            _ => Status::Delivered,
        };
        let binding = Binding {
            root: key.root.clone(),
            origin_device_id: key.origin.clone(),
            recipient_device_id: recipient.clone(),
            to_session: target.clone(),
            message_id: key.id.clone(),
            envelope_commitment: *commitment,
        };
        let proof = base64_encode(&binding.sign(&h.config.device, status)?);
        let (origin, mid) = (key.origin.clone(), key.id.clone());
        let scope = h.scope.clone();
        let (live, receipt) = persistence_io(rt, move |db, now| {
            Ok((db.defer_receipt(&scope, &receipt, now)?, receipt))
        }).await?;
        if !live || !h.same_identity(rt) {
            continue;
        }
        let outcome = call(
            client,
            Request::Receipt {
                v: VERSION,
                id: rpc_id(),
                origin_device_id: origin,
                message_id: mid,
                status: receipt.status.clone(),
                proof,
            },
        )
        .await?;
        match outcome {
            Outcome::ReceiptAck { .. } => {}
            Outcome::Error { code, .. } if matches!(code.as_str(), "not_found" | "invalid_argument") => {}
            Outcome::Error { .. } => continue, // Retry transient/unknown errors.
            _ => return Err(Invalid),
        }
        let scope = h.scope.clone();
        persistence_io(rt, move |db, _| db.ack(&scope, &receipt)).await?;
    }
    let scope = h.scope.clone();
    persistence_io(rt, move |db, now| db.next_receipt(&scope, now)).await
}

// The resolved candidate carries the exact identity and current mesh generation.
// A failover never repeats directory or policy resolution.
pub(super) async fn send(
    rt: &Runtime,
    origin: &str,
    query: &str,
    body: &str,
    mode: &str,
) -> Option<Result<Value, String>> {
    let h = rt.state.lock().unwrap().incoming.replay.relay.clone()?;
    // A fingerprint is an identity selector, not a direct peer's mutable
    // display label. Resolve a verified pinned route before trying its link.
    let by_fingerprint = query.rsplit_once('@').is_some_and(|(_, selector)| manifest::fingerprint(selector));
    let direct = if by_fingerprint {
        None
    } else {
        rt.resolve_with_link(query).await.ok()
    };
    let resolve = |query: &str| h.resolve_target(rt, query, rt.clock.now_ms());
    if query.starts_with("webhook/") {
        if direct.is_some() || !query.contains('@') {
            return None;
        }
        let target = match resolve(query) {
            Ok(Some(target)) => target,
            Ok(None) if !by_fingerprint => return None,
            Ok(None) => return Some(Err("unknown verified relay endpoint".into())),
            Err(error) => return Some(Err(error.into())),
        };
        target.endpoint()?;
        return Some(endpoint::send(rt, &h, target, origin, body, mode).await);
    }
    let root = identity::fingerprint(&h.config.root);
    let (session, device, direct_link, pinned) = match direct {
        Some((_, None)) => return None,
        Some((row, Some(id))) => {
            let state = rt.state.lock().unwrap();
            let link = state.links.try_get(id)?;
            let session = str_field(&row, "id");
            if !replay::valid_device_session(session) {
                return None;
            }
            let device = link.mesh_fingerprint.clone();
            drop(state);
            let pinned = match resolve(&format!("{session}@{device}")) {
                Ok(target) => target?,
                Err(error) => return Some(Err(error.into())),
            };
            if !pinned_usable(&h, &pinned, rt.clock.now_ms()) {
                return None;
            }
            (session.to_owned(), device, Some(id), Some(pinned))
        }
        None => {
            let target = match resolve(query) {
                Ok(Some(target)) => target,
                // No relay entry rules out the relay only. The mesh path
                // matches a fingerprint against its links, never their labels.
                Ok(None) => return None,
                Err(error) => return Some(Err(error.into())),
            };
            (
                target.session().to_owned(),
                target.device().to_owned(),
                None,
                Some(target),
            )
        }
    };
    Some(
        send_resolved(
            rt,
            h,
            origin,
            &session,
            &device,
            direct_link,
            pinned,
            root,
            body,
            mode,
        )
        .await,
    )
}

#[allow(clippy::too_many_arguments)]
async fn send_resolved(
    rt: &Runtime,
    h: Handle,
    origin: &str,
    session: &str,
    device: &str,
    link: Option<LinkId>,
    pinned: Option<Target>,
    root: String,
    body: &str,
    mode: &str,
) -> Result<Value, String> {
    if !h.active_config(rt) {
        return Err("relay configuration changed".into());
    }
    super::check_from_mode(mode)?;
    // The relay wire requires an explicit mode; ordinary plugin and MCP
    // replies omit it. Normalize before either direct or relay attempts.
    let mode = if mode.is_empty() { "prompting" } else { mode };
    if rt.cfg.remote_messages == "refuse" {
        return Err(super::delivery::REMOTE_REFUSED.into());
    }
    if !origin.is_empty() {
        let (row, route) = rt.resolve_with_link(origin).await?;
        if route.is_some() || !rt.local_agent(&row) || str_field(&row, "id") != origin {
            return Err("invalid local sender".into());
        }
        if origin.starts_with("claude/") {
            rt.native.check_remote_source(origin)?;
        }
    }
    let now = e2ee::local_now(rt).map_err(|_| "relay replay state unavailable")?;
    let credential = manifest::member(&h.config.root, h.config.credential.clone(), now)
        .map_err(|_| "relay membership unavailable")?;
    let expires = now
        .checked_add(super::prekey::QUEUE_TTL_MS)
        .ok_or("invalid time")?
        .min(credential.evidence.not_after_ms);
    let session_origin = (!origin.is_empty()).then(|| origin.to_owned());
    let mid = rpc_id();
    let routing = Routing {
        message_id: mid.clone(),
        expected_recipient_device_id: device.into(),
        to_session: session.into(),
        from_session: session_origin.clone(),
        reply_to: session_origin,
        from_mode: mode.into(),
        created_at_ms: now,
        expires_at_ms: expires,
    };
    let (link, generation) = {
        let mut state = rt.state.lock().unwrap();
        let candidate = link.or_else(|| {
            state
                .links
                .mesh_identity_rows()
                .into_iter()
                .find(|(_, _, fp)| fp == device)
                .map(|(id, _, _)| id)
        });
        let selected = candidate
            .and_then(|id| state.links.try_get(id))
            .and_then(|l| {
                l.connection
                    .writer
                    .as_ref()
                    .map(|_| l.connection.generation)
            });
        state.prune_deliveries(now);
        state.admit(&mid, origin, session, true, now)?;
        state.messages.get_mut(&mid).unwrap().outbound_link = candidate;
        (candidate, selected)
    };
    let response = async {
        if let Some(link) = link {
            let request = json!({"type":"send","to":session,"body":body,"reply_to":origin,"from_mode":mode,
                "message_id":mid,"created_at_ms":now,"expires_at_ms":expires});
            match link_rpc::device_attempt(rt,link,&root,generation,request).await {
                DirectAttempt::NoWrite => {},
                DirectAttempt::Failed {status,error} => return Ok(json!({"message_id":mid,"status":status,"error":error})),
                DirectAttempt::Reply(v) if v["type"] == "error" => return Ok(json!({"message_id":mid,"status":v["code"],"error":v["message"]})),
                DirectAttempt::Reply(v) if v["type"] == "send" && v["message_id"] == mid && v["status"] == "accepted" => {
                    return Ok(json!({"message_id":mid,"status":"accepted"}));
                }
                DirectAttempt::Reply(_) => return Ok(json!({"message_id":mid,"status":"unknown","error":"invalid direct send acknowledgement"})),
            }
        }
        if !h.active_config(rt) { return Err("relay configuration changed"); }
        let Some(target) = pinned else { return Ok(json!({"message_id":mid,"status":"unavailable","error":"no verified relay target"})); };
        if !target.belongs_to(&h.config.root) || target.device() != device || target.session() != session { return Err("relay route binding mismatch"); }
        {
            let mut state = rt.state.lock().unwrap();
            if state.incoming.replay.relay.as_ref().is_none_or(|live| live.generation != h.generation || live.scope != h.scope) { return Err("relay link unavailable"); }
            // Only after a certified no-write may receipts for this business
            // record become relay-eligible. No provisional direct settlement.
            if !state.messages.contains_key(&mid) { return Err("delivery route expired"); }
            state.track_relay_origin(&mid, origin)?;
            let delivery = state.messages.get_mut(&mid).unwrap();
            delivery.outbound_link = None;
            delivery.relay_authority = true;
        }
        let (tx,rx) = oneshot::channel();
        let turn = Turn::new();
        h.commands.try_send(Command::Send {target:Box::new(target),routing:Box::new(routing),body:body.to_owned(),turn:turn.clone(),result:tx}).map_err(|_| "relay queue unavailable")?;
        match queued(turn, rx).await {
            Queued::Answered(response) => response,
            Queued::NotStarted => Ok(json!({"message_id":mid,"status":"unavailable","error":"relay send not started"})),
            Queued::Unknown => Ok(json!({"message_id":mid,"status":"unknown","error":"relay send outcome unknown"})),
        }
    }.await;
    if let Ok(value) = &response {
        let mut state = rt.state.lock().unwrap();
        if let Some(d) = state.messages.get_mut(&mid) {
            d.consider(str_field(value, "status"), true, rt.clock.now_ms());
        }
    }
    response.map_err(str::to_owned)
}

fn pinned_usable(h: &Handle, target: &Target, now: u64) -> bool {
    match &h.crypto {
        Crypto::Hpke(_) => target.prekey().is_some_and(|key| now < key.not_after_ms()),
        #[cfg(test)]
        Crypto::Fixture(_) => true,
    }
}

pub(super) fn merge(rt: &Runtime, rows: &mut Vec<Value>) {
    let (handle, mesh) = {
        let state = rt.state.lock().unwrap();
        let Some(h) = state.incoming.replay.relay.clone() else {
            return;
        };
        (
            h,
            state
                .links
                .routed_directory_rows()
                .into_iter()
                .filter_map(|(id, row)| {
                    let link = state.links.try_get(id)?;
                    Some((
                        link.connection.mesh_root.clone(),
                        link.mesh_fingerprint.clone(),
                        str_field(&row, "id").to_owned(),
                    ))
                })
                .collect::<std::collections::HashSet<_>>(),
        )
    };
    let root = identity::fingerprint(&handle.config.root);
    let own = identity::fingerprint(handle.config.device.spki());
    let local: std::collections::HashSet<_> = rows
        .iter()
        .filter(|r| !super::remote_target(r, &rt.machine))
        .map(|r| str_field(r, "id").to_owned())
        .collect();
    for (device, _label, r) in handle.directory.lock().unwrap().rows(rt.clock.now_ms()) {
        if device == own
            || (r.endpoint.is_none() && local.contains(&r.id))
            || mesh.contains(&(root.clone(), device.clone(), r.id.clone()))
        {
            continue;
        }
        // Relay evidence alone cannot establish machine-name uniqueness.
        let mut row = json!({"id":r.id,"machine_id":device,"name":r.name,"harness":r.harness,"cwd":r.cwd});
        if let Some(ep) = r.endpoint {
            row["plaintext"] = json!(true);
            row["machine_name"] = json!(ep.machine);
            row["endpoint_generation"] = json!(ep.address.generation);
            row["endpoint_expires_at_ms"] = json!(ep.expires_at_ms);
        }
        rows.push(row);
    }
}

fn rpc_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[cfg(test)]
fn fixture_seal(key: &[u8; 32], body: &[u8]) -> Result<Vec<u8>, Invalid> {
    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::CHACHA20_POLY1305, key).map_err(|_| Invalid)?,
    );
    let mut nonce = [0; 12];
    SystemRandom::new().fill(&mut nonce).map_err(|_| Invalid)?;
    let mut data = body.to_vec();
    key.seal_in_place_append_tag(
        aead::Nonce::assume_unique_for_key(nonce),
        aead::Aad::empty(),
        &mut data,
    )
    .map_err(|_| Invalid)?;
    let mut out = nonce.to_vec();
    out.extend(data);
    Ok(out)
}

#[cfg(test)]
fn fixture_open(key: &[u8; 32], mut data: Vec<u8>) -> Result<String, Invalid> {
    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::CHACHA20_POLY1305, key).map_err(|_| Invalid)?,
    );
    let (nonce, body) = data.split_first_chunk_mut::<12>().ok_or(Invalid)?;
    let body = key
        .open_in_place(
            aead::Nonce::assume_unique_for_key(*nonce),
            aead::Aad::empty(),
            body,
        )
        .map_err(|_| Invalid)?;
    String::from_utf8(body.to_vec()).map_err(|_| Invalid)
}
