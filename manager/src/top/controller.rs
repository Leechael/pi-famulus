//! The `top` session without a screen: state, the collector, the live agent
//! link, copying and stopping. The TUI (`top::run`) and the desktop GUI both
//! drive one of these, so every key and action behaves the same in both.
//!
//! A frontend loops: draw from [`Controller::state`], await either its own
//! input (handed to [`Controller::input`]) or [`Controller::wait`], then call
//! [`Controller::settle`] before drawing again.

use super::collector::{CollectView, Collector, Tick};
use super::live::{LiveCmd, LiveMsg};
use super::model::TopState;
use super::{apply_latest, apply_live, dispatch, sync_live, AskJob, CollectorCmd, CopyJob, Ended, Input, Lease};
use crate::client;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

/// How long quitting waits for what keys asked the daemon for. A daemon
/// that works answers in about a millisecond; one that does not must not
/// keep the user from quitting.
const QUIT_WAIT: Duration = Duration::from_secs(2);

/// How the first of `jobs` to end has ended, and its place among them.
/// There must be one.
async fn next_ended(jobs: &mut [AskJob]) -> (Result<Ended, tokio::task::JoinError>, usize) {
    let (ended, at, _) = futures_util::future::select_all(jobs.iter_mut().map(|job| &mut job.task)).await;
    (ended, at)
}

pub struct Controller {
    state: TopState,
    home: PathBuf,
    cmd_tx: mpsc::UnboundedSender<CollectorCmd>,
    tick_rx: mpsc::Receiver<Result<Tick, String>>,
    live_tx: mpsc::UnboundedSender<LiveMsg>,
    live_rx: mpsc::UnboundedReceiver<LiveMsg>,
    live_slot: Option<(String, mpsc::UnboundedSender<LiveCmd>)>,
    copy_job: Option<CopyJob>,
    /// The requests of `state.asks` that are out with the daemon.
    ask_jobs: Vec<AskJob>,
    /// Requests that ended badly since the last frame: `wait` put their
    /// lines in the footer, and no frame has shown it yet.
    unshown: Vec<String>,
    /// After a quit: see `unsaid`.
    unsaid: Vec<String>,
    collector: tokio::task::JoinHandle<()>,
    _lease: Lease,
}

impl Controller {
    /// Starts the collector and the supervision lease; needs a tokio
    /// runtime. `focus` opens that node's detail once it appears.
    pub fn start(
        home: &Path,
        interval_ms: u64,
        session: Option<String>,
        cwd: Option<String>,
        focus: Option<String>,
    ) -> Controller {
        let mut state = TopState::new(interval_ms, session, cwd);
        state.focus = focus;
        state.message = Some("loading…".into());

        // The live view is `serve` with a screen: it supervises the manager
        // until it exits. A manager is started only from the daemon binary
        // the program declared (`daemon_binary`); with none declared this
        // waits for one and leases when it appears.
        let lease_home = home.to_path_buf();
        let lease = Lease(tokio::spawn(async move {
            client::hold_supervision(&lease_home, |_| {}).await;
        }));

        let (live_tx, live_rx) = mpsc::unbounded_channel::<LiveMsg>();
        let (tick_tx, tick_rx) = mpsc::channel::<Result<Tick, String>>(1);
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<CollectorCmd>();
        let home_buf = home.to_path_buf();
        let start_interval = state.interval_ms.max(100);
        let start_view = CollectView::from_state(&state);
        let collector = tokio::spawn(async move {
            let mut collector = Collector::new(home_buf);
            let mut interval = tokio::time::interval(Duration::from_millis(start_interval));
            interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut paused = false;
            let mut view = start_view;
            loop {
                tokio::select! {
                    _ = interval.tick(), if !paused => {
                        let _ = tick_tx.send(collector.tick(&view).await).await;
                        if collector.disk_stale() {
                            collector.refresh_disk().await;
                            let _ = tick_tx.send(collector.tick(&view).await).await;
                        }
                    }
                    Some(cmd) = cmd_rx.recv() => match cmd {
                        CollectorCmd::View(v) => view = v,
                        CollectorCmd::SetInterval(ms) => {
                            interval = tokio::time::interval(Duration::from_millis(ms.max(100)));
                            interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
                        }
                        CollectorCmd::Pause(p) => paused = p,
                        CollectorCmd::Refresh => {
                            let _ = tick_tx.send(collector.tick(&view).await).await;
                        }
                        CollectorCmd::Tails => {
                            let _ = tick_tx.send(Ok(collector.tails(&view))).await;
                        }
                    },
                    else => break,
                }
            }
        });

        Controller {
            state,
            home: home.to_path_buf(),
            cmd_tx,
            tick_rx,
            live_tx,
            live_rx,
            live_slot: None,
            copy_job: None,
            ask_jobs: Vec::new(),
            unshown: Vec::new(),
            unsaid: Vec::new(),
            collector,
            _lease: lease,
        }
    }

    pub fn state(&self) -> &TopState {
        &self.state
    }

    /// For the frontend's own drawing bookkeeping (scroll offsets, hit
    /// rectangles); behavior changes go through [`Controller::input`].
    pub fn state_mut(&mut self) -> &mut TopState {
        &mut self.state
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Handles one input. `Ok(true)` means quit; by then what keys asked
    /// the daemon for has been sent and given a moment (`leave`).
    pub async fn input(&mut self, input: Input) -> Result<bool, String> {
        let quit = dispatch(&mut self.state, input, &self.home, &self.cmd_tx).await?;
        if quit {
            self.leave().await;
        }
        Ok(quit)
    }

    /// Quitting must not lose what a key asked for. A frontend reads keys
    /// in batches: a stop that was confirmed and `q`, read together, would
    /// end it before the stop was sent. This sends the requests that are
    /// not out yet and gives each one that changes something `QUIT_WAIT` to
    /// be answered. The daemon carries out a request it has read whether or
    /// not the client is still there.
    async fn leave(&mut self) {
        self.start_asks();
        let mut unsaid = std::mem::take(&mut self.unshown);
        let answered = async {
            while self.ask_jobs.iter().any(|job| job.ask.unanswered().is_some()) {
                let (ended, at) = next_ended(&mut self.ask_jobs).await;
                unsaid.extend(self.ask_jobs.remove(at).finish(&mut self.state, ended));
            }
        };
        let _ = tokio::time::timeout(QUIT_WAIT, answered).await;
        unsaid.extend(self.ask_jobs.iter().filter_map(|job| job.ask.unanswered()));
        self.unsaid = unsaid;
    }

    /// After a quit: what no frame is left to say. A line for each request
    /// that ended badly since the last frame or while quitting waited for
    /// it, and for each one the daemon had not answered when the wait was
    /// over, which the frontend drops with this controller. A request that
    /// ended well has none. The frontend says these lines where the user
    /// will see them.
    pub fn unsaid(&self) -> &[String] {
        &self.unsaid
    }

    fn start_asks(&mut self) {
        for ask in &self.state.asks {
            if !self.ask_jobs.iter().any(|job| &job.ask == ask) {
                self.ask_jobs.push(AskJob::start(&self.home, ask.clone()));
            }
        }
    }

    /// Waits for the next thing that changes the screen without input: a
    /// collector tick, a live agent message, a finished copy, the answer to
    /// a key's request, or (while something visible animates) the next
    /// spinner frame.
    pub async fn wait(&mut self) {
        let anim = self.state.wants_anim();
        tokio::select! {
            Some(res) = self.tick_rx.recv() => apply_latest(&mut self.state, &mut self.tick_rx, res),
            Some(msg) = self.live_rx.recv() => apply_live(&mut self.state, msg),
            result = async { (&mut self.copy_job.as_mut().unwrap().task).await }, if self.copy_job.is_some() => {
                let job = self.copy_job.take().unwrap();
                let notice = result.unwrap_or_else(|e| format!("copy failed: {e}"));
                job.apply(&mut self.state, notice);
            }
            (ended, at) = next_ended(&mut self.ask_jobs), if !self.ask_jobs.is_empty() => {
                let line = self.ask_jobs.remove(at).finish(&mut self.state, ended);
                self.unshown.extend(line);
                // The view shows what the request changed.
                let _ = self.cmd_tx.send(CollectorCmd::Refresh);
            }
            _ = tokio::time::sleep(Duration::from_millis(80)), if anim => {}
        }
    }

    /// Applies whatever else arrived and starts the work inputs asked for
    /// (copies, requests to the daemon, the live agent link, messages to
    /// it). Call before drawing.
    pub fn settle(&mut self) {
        // The frame that follows shows what `wait` put in the footer.
        self.unshown.clear();
        while let Ok(res) = self.tick_rx.try_recv() {
            apply_latest(&mut self.state, &mut self.tick_rx, res);
        }
        while let Ok(msg) = self.live_rx.try_recv() {
            apply_live(&mut self.state, msg);
        }
        if let Some(request) = self.state.pending_copy.take() {
            self.copy_job = Some(CopyJob::start(request));
        }
        self.start_asks();
        sync_live(&mut self.state, &self.home, &mut self.live_slot, &self.live_tx);
        for (op, text) in std::mem::take(&mut self.state.pending_live) {
            let sent = self
                .live_slot
                .as_ref()
                .is_some_and(|(_, tx)| tx.send(LiveCmd::Send { op, text: text.clone() }).is_ok());
            if !sent {
                if let Some(composer) = self.state.composer.as_mut() {
                    if composer.input.is_empty() {
                        composer.input = text;
                    } else {
                        composer.input.push('\n');
                        composer.input.push_str(&text);
                    }
                }
                self.state.message = Some("the live session is gone; the message was put back".into());
            }
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        if let Some((_, tx)) = self.live_slot.take() {
            let _ = tx.send(LiveCmd::Stop);
        }
        self.collector.abort();
    }
}

