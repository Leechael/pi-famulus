//! Interactive `pi-famulus top` TUI.
//!
//! Entered only when stdin and stdout are terminals and neither `--json` nor
//! `--once` was passed. Restoration of the terminal (raw mode, alternate
//! screen) is guaranteed on return, error, and panic.

pub mod clipboard;
pub mod collector;
pub mod controller;
pub mod live;
pub mod model;
pub mod ui;

use crate::client::{self, HelloMode};
use crate::proto::{RequestKind, UnitOk};
use crate::top::collector::{open_detail, CollectView, Tick};
use crate::top::controller::Controller;
use crate::top::live::{LiveCmd, LiveMsg};
use crate::top::model::{AgentComposer, Chat, CopyRequest, Detail, DetailBody, NodeKind, Tab, TabHit, TopState};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use std::io::{self, stdout};
use std::panic;
use std::path::Path;
use std::time::Duration;
use tokio::sync::mpsc;

enum CollectorCmd {
    View(CollectView),
    SetInterval(u64),
    Pause(bool),
    Refresh,
    Tails,
}

/// Ends the supervision lease when the live view exits.
struct Lease(tokio::task::JoinHandle<()>);
impl Drop for Lease {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Replacing a copy or leaving the TUI cancels its helper and reaps it.
struct CopyJob {
    detail_id: String,
    pending_notice: String,
    task: tokio::task::JoinHandle<String>,
}

impl CopyJob {
    fn start(request: CopyRequest) -> Self {
        let pending_notice = format!("copying {}…", request.what);
        let task = tokio::spawn(async move { copy_notice(request.what, &request.text).await });
        Self { detail_id: request.detail_id, pending_notice, task }
    }

    fn apply(&self, state: &mut TopState, notice: String) {
        if let Some(d) = state.detail.as_mut() {
            if d.id == self.detail_id && d.notice.as_deref() == Some(self.pending_notice.as_str()) {
                d.notice = Some(notice);
            }
        }
    }
}

impl Drop for CopyJob {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What the Network tab says while a reconnect is with the daemon.
const RECONNECTING: &str = "reconnecting…";

/// How long `r` waits for the daemon. A daemon that works answers at once:
/// it only wakes its dialers. The client alone would wait 30s for each of
/// its three answers.
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The request `r` on the Network tab sends, off the loop that draws and
/// reads keys. Leaving the frontend drops it, which gives the request up.
struct ReconnectJob {
    task: tokio::task::JoinHandle<String>,
}

impl ReconnectJob {
    fn start(home: &Path) -> Self {
        let home = home.to_path_buf();
        let task = tokio::spawn(async move {
            match tokio::time::timeout(RECONNECT_TIMEOUT, client::reconnect_messaging(&home)).await {
                // Ok or Err, it is the line to show: what was asked, or why not.
                Ok(Ok(line)) | Ok(Err(line)) => line,
                Err(_) => format!(
                    "reconnect timed out: the daemon did not answer within {}s",
                    RECONNECT_TIMEOUT.as_secs()
                ),
            }
        });
        Self { task }
    }

    /// The request ended: the tab shows what came of it.
    fn finish(state: &mut TopState, line: Result<String, tokio::task::JoinError>) {
        state.reconnecting = false;
        state.message = Some(line.unwrap_or_else(|e| format!("reconnect failed: {e}")));
    }
}

impl Drop for ReconnectJob {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn wants_interactive(json: bool, once: bool) -> bool {
    !json && !once && crate::sys::stdio_interactive()
}

pub async fn run(
    home: &Path,
    interval_ms: u64,
    session: Option<String>,
    cwd: Option<String>,
    focus: Option<String>,
) -> Result<(), String> {
    let mut ctl = Controller::start(home, interval_ms, session, cwd, focus);
    let _guard = TerminalGuard::enter().map_err(|e| e.to_string())?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout())).map_err(|e| e.to_string())?;

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || loop {
        match event::poll(Duration::from_millis(200)) {
            Ok(true) => match event::read() {
                Ok(ev) => {
                    if ev_tx.send(ev).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            },
            Ok(false) => {}
            Err(_) => break,
        }
    });

    loop {
        terminal.draw(|f| ui::draw(f, ctl.state_mut())).map_err(|e| e.to_string())?;
        tokio::select! {
            () = ctl.wait() => {}
            Some(ev) = ev_rx.recv() => {
                if let Some(input) = Input::from_event(ev) {
                    if ctl.input(input).await? {
                        break;
                    }
                }
            }
        }
        while let Ok(ev) = ev_rx.try_recv() {
            if let Some(input) = Input::from_event(ev) {
                if ctl.input(input).await? {
                    return Ok(());
                }
            }
        }
        ctl.settle();
    }
    Ok(())
}

/// What a frontend hands the controller: the TUI's crossterm events, or
/// the GUI's native actions (`Action`).
#[derive(Debug, Clone)]
pub enum Input {
    Key(KeyEvent),
    Mouse(MouseEvent),
    Action(Action),
}

/// A pointer or text action from a frontend that knows what it clicked
/// (the GUI), rather than a terminal cell. Each runs the same code as the
/// TUI's mouse handling for that target.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// A click on a row: selects it; on the selected row, folds / unfolds a
    /// tree branch or opens the detail; a second click within 400ms opens.
    RowClick(String),
    /// A double-click on a row: opens its detail.
    RowOpen(String),
    /// A click on the table header: the next sort key.
    HeaderClick,
    /// A click on a tab, the scope, or the sort control.
    TabBar(TabHit),
    /// A click on a detail stream tab (`output` / `stderr`).
    DetailTab(usize),
    /// A click on a fold chevron in an agent thread.
    Fold(usize),
    /// Wheel ticks; positive scrolls down. At most [`MAX_WHEEL_TICKS`] are
    /// performed per action.
    Wheel(i32),
    /// Drag on the detail's scrollbar, as a fraction of its track.
    ScrollTo(f32),
    /// The text of the open prompt (filter, output search, or agent input).
    Text(String),
    /// A click on an overlay's backdrop.
    Dismiss,
}

impl Input {
    fn from_event(ev: Event) -> Option<Input> {
        match ev {
            Event::Key(key) => Some(Input::Key(key)),
            Event::Mouse(mouse) => Some(Input::Mouse(mouse)),
            _ => None,
        }
    }
}

fn apply_latest(state: &mut TopState, tick_rx: &mut mpsc::Receiver<Result<Tick, String>>, first: Result<Tick, String>) {
    let mut last_full = None;
    let mut last_tails = None;
    let mut tails_after_full = false;
    let mut err = None;
    let mut take = |res: Result<Tick, String>| match res {
        Err(e) => err = Some(e),
        Ok(t) if t.snap.is_some() => {
            last_full = Some(t);
            tails_after_full = false;
        }
        Ok(t) => {
            last_tails = Some(t);
            tails_after_full = true;
        }
    };
    take(first);
    while let Ok(next) = tick_rx.try_recv() {
        take(next);
    }
    if let Some(e) = err {
        state.message = Some(e);
    }
    if let Some(t) = last_full {
        apply_tick(state, t);
    }
    if tails_after_full {
        if let Some(t) = last_tails {
            apply_tick(state, t);
        }
    }
}

async fn dispatch(
    state: &mut TopState,
    input: Input,
    home: &Path,
    cmd_tx: &mpsc::UnboundedSender<CollectorCmd>,
) -> Result<bool, String> {
    let prev_interval = state.interval_ms;
    let prev_paused = state.paused;
    let prev_view = CollectView::from_state(state);
    if handle_input(state, input, home).await? {
        return Ok(true);
    }
    if state.interval_ms != prev_interval {
        let _ = cmd_tx.send(CollectorCmd::SetInterval(state.interval_ms));
    }
    if state.paused != prev_paused {
        let _ = cmd_tx.send(CollectorCmd::Pause(state.paused));
    }
    let next_view = CollectView::from_state(state);
    if next_view != prev_view {
        let _ = cmd_tx.send(CollectorCmd::View(next_view));
        if state.preview || state.detail.is_some() {
            let _ = cmd_tx.send(CollectorCmd::Tails);
        }
    }
    if state.want_refresh {
        state.want_refresh = false;
        let _ = cmd_tx.send(CollectorCmd::Refresh);
    }
    Ok(false)
}

fn apply_tick(state: &mut TopState, tick: Tick) {
    if let Some(snap) = &tick.snap {
        state.apply(snap, &tick.events, &tick.kind_slots);
        if state.message.as_deref() == Some("loading…") {
            state.message = None;
        }
    }
    state.apply_network(tick.network);
    state.preview_body = tick.preview_body;
    let body = tick.detail_body;
    let live = state.composer.as_ref().map(|c| c.connected).unwrap_or(false);
    if !live {
        if let Some(body) = body {
            if let Some(d) = state.detail.as_mut() {
                d.body = body;
            }
        }
    }
    let focus = state.focus.is_some() && state.detail.is_none();
    if focus {
        open_focused(state);
    }
}

fn open_focused(state: &mut TopState) {
    let Some(id) = state.focus.clone() else { return };
    state.focus = None;
    if state.nodes.contains_key(&id) {
        state.selected = Some(id.clone());
    }
    if let Some(d) = open_detail(state) {
        if d.id == id {
            state.detail = Some(d);
            return;
        }
    }
    state.detail = Some(Detail {
        id: id.clone(),
        tab: 0,
        follow: true,
        hold: false,
        scroll: 0,
        title: id,
        tabs: Vec::new(),
        body: DetailBody::Conversation(Chat {
            turns: Vec::new(),
            agent: String::new(),
            stats: Vec::new(),
            note: None,
            running: false,
        }),
        wrap_len: 0,
        view_h: 0,
        tools_expanded: false,
        open: std::collections::HashSet::new(),
        hits: Vec::new(),
        log: crate::top::model::LogView::default(),
        fold_count: 0,
        cmd_full: false,
        notice: None,
    });
}

fn sync_live(
    state: &mut TopState,
    home: &Path,
    slot: &mut Option<(String, mpsc::UnboundedSender<LiveCmd>)>,
    live_tx: &mpsc::UnboundedSender<LiveMsg>,
) {
    let want = state.detail.as_ref().filter(|d| d.tabs.is_empty()).map(|d| d.id.clone());
    match (want, slot.as_ref().map(|(id, _)| id.clone())) {
        (Some(id), Some(cur)) if cur == id => {}
        (Some(id), _) => {
            if let Some((_, tx)) = slot.take() {
                let _ = tx.send(LiveCmd::Stop);
            }
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let tx = live_tx.clone();
            let home = home.to_path_buf();
            let watch_id = id.clone();
            tokio::spawn(async move { live::run(home, watch_id, tx, cmd_rx).await });
            *slot = Some((id.clone(), cmd_tx));
            if state.composer.as_ref().map(|c| c.child_id.as_str()) != Some(id.as_str()) {
                state.composer = Some(AgentComposer::new(id));
            }
        }
        (None, Some(_)) => {
            if let Some((_, tx)) = slot.take() {
                let _ = tx.send(LiveCmd::Stop);
            }
            state.composer = None;
        }
        (None, None) => {}
    }
}

fn apply_live(state: &mut TopState, msg: LiveMsg) {
    let Some(composer) = state.composer.as_mut() else { return };
    let Some(detail) = state.detail.as_mut() else { return };
    if detail.id != composer.child_id {
        return;
    }
    match msg {
        LiveMsg::Error(text) => state.message = Some(text),
        LiveMsg::Disconnected(text) => {
            composer.connected = false;
            state.message = Some(text);
        }
        LiveMsg::Restored(text) => {
            if !text.is_empty() {
                composer.input = text;
            }
            composer.esc_armed = false;
            state.message = Some("aborted; queued text is back in the input".into());
        }
        LiveMsg::Turns(turns) => {
            composer.connected = true;
            composer.draft = false;
            conversation(detail).turns = turns;
            detail.follow = true;
        }
        LiveMsg::Delta(delta) => {
            composer.connected = true;
            let chat = conversation(detail);
            if composer.draft {
                if let Some(last) = chat.turns.last_mut() {
                    last.text.push_str(&delta);
                }
            } else {
                composer.draft = true;
                chat.turns.push(crate::inspect::TranscriptTurn {
                    role: "assistant".into(),
                    tool: None,
                    args: None,
                    text: delta,
                    ts: None,
                    error: false,
                });
            }
            chat.running = true;
        }
        LiveMsg::Assistant(text) => {
            composer.connected = true;
            let chat = conversation(detail);
            if composer.draft {
                if let Some(last) = chat.turns.last_mut() {
                    last.text = text;
                }
                composer.draft = false;
            } else {
                chat.turns.push(crate::inspect::TranscriptTurn {
                    role: "assistant".into(),
                    tool: None,
                    args: None,
                    text,
                    ts: None,
                    error: false,
                });
            }
        }
        LiveMsg::User(text) => {
            composer.connected = true;
            composer.draft = false;
            conversation(detail).turns.push(crate::inspect::TranscriptTurn {
                role: "user".into(),
                tool: None,
                args: None,
                text,
                ts: None,
                error: false,
            });
        }
        LiveMsg::State { activity, residency, cache } => {
            composer.connected = true;
            if !activity.is_empty() {
                composer.activity = activity;
            }
            if !residency.is_empty() {
                composer.residency = residency;
            }
            if !cache.is_empty() {
                composer.cache = cache;
            }
            if let DetailBody::Conversation(chat) = &mut detail.body {
                chat.running = composer.activity == "running";
            }
        }
        LiveMsg::Meta { model, context } => {
            if !model.is_empty() {
                composer.model = model;
            }
            if !context.is_empty() {
                composer.context = context;
            }
        }
    }
}

fn conversation(detail: &mut Detail) -> &mut Chat {
    if !matches!(detail.body, DetailBody::Conversation(_)) {
        detail.body = DetailBody::Conversation(Chat {
            turns: Vec::new(),
            agent: String::new(),
            stats: Vec::new(),
            note: None,
            running: false,
        });
    }
    match &mut detail.body {
        DetailBody::Conversation(chat) => chat,
        _ => unreachable!(),
    }
}

async fn handle_input(state: &mut TopState, input: Input, home: &Path) -> Result<bool, String> {
    match input {
        Input::Key(key) => handle_key(state, key, home).await,
        Input::Mouse(mouse) => {
            handle_mouse(state, mouse);
            Ok(false)
        }
        Input::Action(action) => {
            handle_action(state, action);
            Ok(false)
        }
    }
}

/// The most wheel ticks one `Action::Wheel` performs. A frontend derives the
/// count from a pointer delta; a wild delta must not spin here.
pub(crate) const MAX_WHEEL_TICKS: u32 = 64;

pub(crate) fn handle_action(state: &mut TopState, action: Action) {
    let blocked = state.help || state.confirm_stop.is_some();
    match action {
        Action::Wheel(_) if blocked => {}
        Action::Wheel(ticks) => {
            for _ in 0..ticks.unsigned_abs().min(MAX_WHEEL_TICKS) {
                wheel(state, ticks > 0);
            }
        }
        Action::Dismiss => state.help = false,
        _ if state.confirm_stop.is_some() => {}
        _ if state.help => state.help = false,
        Action::DetailTab(tab) => {
            if let Some(d) = state.detail.as_mut() {
                set_detail_tab(d, tab);
            }
        }
        Action::Fold(id) => {
            if let Some(d) = state.detail.as_mut() {
                toggle_fold(d, id);
            }
        }
        Action::ScrollTo(fraction) => {
            if let Some(d) = state.detail.as_mut() {
                scroll_to(d, fraction);
            }
        }
        Action::Text(text) => set_prompt_text(state, text),
        _ if state.detail.is_some() => {}
        Action::RowClick(id) => {
            if let Some(i) = state.visible.iter().position(|v| v.id == id) {
                click_row(state, i);
            }
        }
        Action::RowOpen(id) => {
            if state.visible.iter().any(|v| v.id == id) {
                state.selected = Some(id);
                if let Some(d) = open_detail(state) {
                    state.detail = Some(d);
                }
            }
        }
        Action::HeaderClick => state.cycle_sort(false),
        Action::TabBar(hit) => tab_hit(state, hit),
    }
}

/// The open prompt's text, as typing it key by key would leave it.
fn set_prompt_text(state: &mut TopState, text: String) {
    if state.confirm_stop.is_some() {
        return;
    }
    if state.filter_editing {
        state.set_filter(text);
        return;
    }
    let live = state
        .detail
        .as_ref()
        .is_some_and(|d| d.tabs.is_empty() && state.composer.as_ref().is_some_and(|c| c.child_id == d.id));
    if live {
        if let Some(c) = state.composer.as_mut() {
            c.esc_armed = false;
            c.input = text;
        }
        return;
    }
    if let Some(d) = state.detail.as_mut() {
        if matches!(d.body, DetailBody::Log { .. }) && d.log.editing {
            d.log.query = text;
            d.log.seek = true;
        }
    }
}

fn wheel(state: &mut TopState, down: bool) {
    match (state.detail.as_mut(), down) {
        (Some(d), true) => detail_scroll_down(d, 3),
        (Some(d), false) => detail_scroll_up(d, 3),
        // The Network tab's cursor stays on PEERS; the wheel scrolls REMOTE AGENTS.
        (None, _) if state.tab == Tab::Network => state.scroll_remote(if down { 1 } else { -1 }),
        (None, true) => state.move_sel(1),
        (None, false) => state.move_sel(-1),
    }
}

async fn handle_key(state: &mut TopState, key: KeyEvent, home: &Path) -> Result<bool, String> {
    if key.kind != KeyEventKind::Press {
        return Ok(false);
    }
    // Ctrl+C quits from anywhere, overlays and prompts included.
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C')) {
        return Ok(true);
    }
    if state.confirm_stop.is_some() {
        return handle_confirm(state, key, home).await;
    }
    if state.filter_editing {
        return Ok(handle_filter(state, key));
    }
    if state.help {
        if matches!(key.code, KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Esc) {
            state.help = false;
        }
        return Ok(false);
    }
    if state.detail.is_some() {
        return Ok(handle_detail(state, key));
    }
    handle_main(state, key, home).await
}

async fn handle_confirm(state: &mut TopState, key: KeyEvent, home: &Path) -> Result<bool, String> {
    match key.code {
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
            let id = state.confirm_stop.take().unwrap();
            match stop_task(home, &id).await {
                Ok(()) => state.message = Some(format!("stopped {id}")),
                Err(e) => state.message = Some(e),
            }
            state.want_refresh = true;
        }
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
            state.confirm_stop = None;
        }
        _ => {}
    }
    Ok(false)
}

fn handle_mouse(state: &mut TopState, ev: MouseEvent) {
    // The wheel never moves the table under the help or stop prompt.
    let blocked = state.help || state.confirm_stop.is_some();
    match ev.kind {
        MouseEventKind::ScrollDown | MouseEventKind::ScrollUp if blocked => {}
        MouseEventKind::ScrollDown => wheel(state, true),
        MouseEventKind::ScrollUp => wheel(state, false),
        MouseEventKind::Down(MouseButton::Left) => handle_mouse_click(state, ev.column, ev.row),
        MouseEventKind::Drag(MouseButton::Left) if state.mouse.dragging_bar => {
            drag_scrollbar(state, ev.row);
        }
        MouseEventKind::Up(_) => state.mouse.dragging_bar = false,
        _ => {}
    }
}

fn handle_mouse_click(state: &mut TopState, col: u16, row: u16) {
    if state.confirm_stop.is_some() {
        return;
    }
    if state.help {
        state.help = false;
        return;
    }
    if let Some(d) = state.detail.as_mut() {
        if row == d.log.tab_y && !d.log.tab_hits.is_empty() {
            if let Some(&(_, _, tab)) = d.log.tab_hits.iter().find(|(x0, x1, _)| col >= *x0 && col < *x1) {
                set_detail_tab(d, tab);
                return;
            }
        }
        if state.mouse.scrollbar.contains(col, row) {
            state.mouse.dragging_bar = true;
            drag_scrollbar(state, row);
            return;
        }
        if state.mouse.chat.contains(col, row) {
            toggle_fold_at(state, col, row);
            return;
        }
        return;
    }
    if state.mouse.tabs.contains(col, row) {
        click_tab_bar(state, col);
        return;
    }
    if !state.mouse.table.contains(col, row) {
        return;
    }
    let local = row.saturating_sub(state.mouse.table.y);
    if local == 0 {
        state.cycle_sort(false);
        return;
    }
    let i = state.scroll.saturating_add(local as usize - 1);
    if i >= state.visible.len() {
        return;
    }
    click_row(state, i);
}

/// A click on visible row `i`: select, then fold / open, or open on a
/// quick second click.
fn click_row(state: &mut TopState, i: usize) {
    let id = state.visible[i].id.clone();
    let now = std::time::Instant::now();
    let dbl = state.mouse.last.as_ref().is_some_and(|(prev, at)| prev == &id && now.duration_since(*at) < Duration::from_millis(400));
    state.mouse.last = Some((id.clone(), now));
    if dbl {
        state.selected = Some(id);
        if let Some(d) = open_detail(state) {
            state.detail = Some(d);
        }
        return;
    }
    if state.selected.as_deref() == Some(id.as_str()) {
        if state.tab == Tab::Tree {
            if state.visible.get(i).is_some_and(|r| r.expanded) {
                state.fold();
            } else {
                state.unfold();
            }
        } else if let Some(d) = open_detail(state) {
            state.detail = Some(d);
        }
        return;
    }
    state.selected = Some(id);
}

fn click_tab_bar(state: &mut TopState, col: u16) {
    let x = col.saturating_sub(state.mouse.tabs.x);
    if let Some(hit) = state.mouse.tab_hits.iter().find(|(x0, x1, _)| x >= *x0 && x < *x1).map(|h| h.2) {
        tab_hit(state, hit);
    }
}

fn tab_hit(state: &mut TopState, hit: TabHit) {
    match hit {
        TabHit::Tab(tab) => state.set_tab(tab),
        TabHit::Scope => state.cycle_scope(),
        TabHit::Sort => state.cycle_sort(false),
    }
}

fn handle_filter(state: &mut TopState, key: KeyEvent) -> bool {
    match key.code {
        KeyCode::Esc => {
            state.filter_editing = false;
            state.set_filter(String::new());
        }
        KeyCode::Enter => state.filter_editing = false,
        KeyCode::Backspace => {
            state.filter.pop();
            let f = state.filter.clone();
            state.set_filter(f);
        }
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            state.filter.push(c);
            let f = state.filter.clone();
            state.set_filter(f);
        }
        _ => {}
    }
    false
}

fn toggle_fold_at(state: &mut TopState, col: u16, row: u16) {
    let Some(d) = state.detail.as_mut() else {
        return;
    };
    let i = row.saturating_sub(state.mouse.chat.y) as usize;
    let Some(hit) = d.hits.get(i).copied().flatten() else {
        return;
    };
    let x = col.saturating_sub(state.mouse.chat.x);
    if x < hit.x0 || x >= hit.x1 {
        return;
    }
    toggle_fold(d, hit.id);
}

fn toggle_fold(d: &mut Detail, id: usize) {
    // Leaving "unfold all" by clicking one block folds only that block.
    if d.tools_expanded {
        d.tools_expanded = false;
        d.open = (0..d.fold_count).collect();
    }
    if !d.open.remove(&id) {
        d.open.insert(id);
    }
}

/// Scroll the detail to `fraction` of its length, as dragging the
/// scrollbar's thumb there does.
fn scroll_to(d: &mut Detail, fraction: f32) {
    let max = d.wrap_len.saturating_sub(d.view_h);
    d.follow = false;
    d.hold = false;
    d.scroll = (fraction.clamp(0.0, 1.0) * max as f32).round() as usize;
}

fn drag_scrollbar(state: &mut TopState, row: u16) {
    let Some(d) = state.detail.as_mut() else {
        return;
    };
    let bar = state.mouse.scrollbar;
    let max = d.wrap_len.saturating_sub(d.view_h);
    let h = bar.h.max(1) as usize;
    let y = (row.saturating_sub(bar.y) as usize).min(h.saturating_sub(1));
    d.follow = false;
    d.hold = false;
    d.scroll = if h <= 1 { 0 } else { y * max / (h - 1) };
}

fn detail_scroll_up(d: &mut Detail, n: usize) {
    d.follow = false;
    d.hold = false;
    d.scroll = d.scroll.saturating_sub(n);
}

fn detail_scroll_down(d: &mut Detail, n: usize) {
    if d.follow {
        return;
    }
    d.hold = false;
    d.scroll = d.scroll.saturating_add(n);
}

/// Switch the detail tab and start the new stream at its live end.
fn set_detail_tab(d: &mut Detail, tab: usize) {
    if tab >= d.tabs.len().max(1) || tab == d.tab {
        return;
    }
    d.tab = tab;
    d.scroll = 0;
    d.follow = true;
    d.log.matches.clear();
    d.log.current = 0;
}

/// `n` / `N`: move to the next / previous painted row holding a match.
fn jump_match(d: &mut Detail, forward: bool) {
    let n = d.log.matches.len();
    if n == 0 {
        return;
    }
    d.log.current = if forward { (d.log.current + 1) % n } else { (d.log.current + n - 1) % n };
    d.follow = false;
    d.scroll = d.log.matches[d.log.current].saturating_sub(d.view_h / 3);
}

/// Copy `text` and describe the outcome for the detail's bottom border.
async fn copy_notice(what: &str, text: &str) -> String {
    if text.is_empty() {
        return format!("no {what} to copy");
    }
    match clipboard::copy(text).await {
        Ok(clipboard::CopyRoute::Native) => format!("copied {what} to clipboard"),
        Ok(clipboard::CopyRoute::Osc52) => format!("sent {what} via OSC 52 (unconfirmed)"),
        Err(e) => e,
    }
}

fn queue_copy(d: &mut Detail, what: &'static str, text: String) -> Option<CopyRequest> {
    if text.is_empty() {
        d.notice = Some(format!("no {what} to copy"));
        None
    } else {
        d.notice = Some(format!("copying {what}…"));
        Some(CopyRequest { detail_id: d.id.clone(), what, text })
    }
}

/// Typing into a task output's search prompt.
fn handle_search(d: &mut Detail, key: KeyEvent) {
    match key.code {
        KeyCode::Esc => {
            d.log.query.clear();
            d.log.editing = false;
            d.log.matches.clear();
            d.log.current = 0;
        }
        KeyCode::Enter => d.log.editing = false,
        KeyCode::Tab => d.log.filter = !d.log.filter,
        KeyCode::Backspace => {
            d.log.query.pop();
            d.log.seek = true;
        }
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            d.log.query.push(c);
            d.log.seek = true;
        }
        _ => {}
    }
}

fn handle_detail(state: &mut TopState, key: KeyEvent) -> bool {
    let live = {
        let Some(d) = state.detail.as_ref() else { return false };
        state.composer.as_ref().is_some_and(|c| c.child_id == d.id) && d.tabs.is_empty()
    };
    if live {
        return handle_live_keys(state, key);
    }
    let Some(d) = state.detail.as_mut() else {
        return false;
    };
    let log = matches!(d.body, DetailBody::Log { .. });
    if log && d.log.editing {
        handle_search(d, key);
        return false;
    }
    d.notice = None;
    match key.code {
        KeyCode::Esc if log && !d.log.query.is_empty() => {
            d.log.query.clear();
            d.log.matches.clear();
        }
        KeyCode::Esc | KeyCode::Char('q') => state.detail = None,
        KeyCode::Char('1') => set_detail_tab(d, 0),
        KeyCode::Char('2') => set_detail_tab(d, 1),
        KeyCode::Char('/') if log => {
            d.log.editing = true;
            d.log.seek = true;
        }
        KeyCode::Char('&') if log => d.log.filter = !d.log.filter,
        KeyCode::Char('n') if log => jump_match(d, true),
        KeyCode::Char('N') if log => jump_match(d, false),
        KeyCode::Char('b') if log => d.log.show_blank = !d.log.show_blank,
        KeyCode::Char('e') if log => d.cmd_full = !d.cmd_full,
        KeyCode::Char('c') if log => {
            if let DetailBody::Log { info, .. } = &d.body {
                let text = info.command.clone();
                state.pending_copy = queue_copy(d, "command", text);
            }
        }
        KeyCode::Char('p') if log => {
            if let DetailBody::Log { info, .. } = &d.body {
                let (what, path) = if d.tab == 1 { ("stderr path", info.stderr.clone()) } else { ("stdout path", info.output.clone()) };
                state.pending_copy = queue_copy(d, what, path);
            }
        }
        KeyCode::Char('f') | KeyCode::Char('F') => {
            d.follow = !d.follow;
            d.hold = !d.follow;
        }
        KeyCode::Char('o') | KeyCode::Char('O') => d.tools_expanded = !d.tools_expanded,
        KeyCode::Up | KeyCode::Char('k') => detail_scroll_up(d, 1),
        KeyCode::Down | KeyCode::Char('j') => detail_scroll_down(d, 1),
        KeyCode::PageUp => detail_scroll_up(d, 16),
        KeyCode::PageDown => detail_scroll_down(d, 16),
        KeyCode::Home | KeyCode::Char('g') => {
            d.follow = false;
            d.scroll = 0;
        }
        KeyCode::End | KeyCode::Char('G') => {
            d.follow = true;
            d.hold = false;
        }
        _ => {}
    }
    false
}

/// Agent detail: letters go to the input line. Arrows still scroll.
/// Enter sends (steered while the child is running). Alt-Enter queues a
/// follow-up. Esc twice clears the queue, aborts, and puts that text back.
fn handle_live_keys(state: &mut TopState, key: KeyEvent) -> bool {
    match key.code {
        KeyCode::Up => {
            if let Some(d) = state.detail.as_mut() { detail_scroll_up(d, 1); }
            return false;
        }
        KeyCode::Down => {
            if let Some(d) = state.detail.as_mut() { detail_scroll_down(d, 1); }
            return false;
        }
        KeyCode::PageUp => {
            if let Some(d) = state.detail.as_mut() { detail_scroll_up(d, 16); }
            return false;
        }
        KeyCode::PageDown => {
            if let Some(d) = state.detail.as_mut() { detail_scroll_down(d, 16); }
            return false;
        }
        KeyCode::Char('q')
            if state.composer.as_ref().is_some_and(|c| c.input.is_empty())
                && !key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            state.detail = None;
            return false;
        }
        _ => {}
    }
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let Some(composer) = state.composer.as_mut() else { return false };
    match key.code {
        KeyCode::Esc => {
            if composer.esc_armed {
                composer.esc_armed = false;
                state.pending_live.push(("abort".into(), String::new()));
                state.message = Some("aborting…".into());
            } else {
                composer.esc_armed = true;
                state.message = Some("esc again aborts this turn".into());
            }
        }
        KeyCode::Enter if alt => {
            composer.esc_armed = false;
            let text = std::mem::take(&mut composer.input);
            if !text.is_empty() {
                state.pending_live.push(("prompt_follow".into(), text));
            }
        }
        KeyCode::Enter => {
            composer.esc_armed = false;
            let text = std::mem::take(&mut composer.input);
            if !text.is_empty() {
                let op = if composer.activity == "running" { "prompt_steer" } else { "prompt" };
                state.pending_live.push((op.into(), text));
            }
        }
        KeyCode::Backspace => {
            composer.esc_armed = false;
            composer.input.pop();
        }
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            composer.esc_armed = false;
            composer.input.push(c);
        }
        _ => {}
    }
    false
}

async fn handle_main(state: &mut TopState, key: KeyEvent, home: &Path) -> Result<bool, String> {
    // A status message lasts until the next key; the key may set a new one.
    // A reconnect that is still with the daemon says so until it ends.
    state.message = state.reconnecting.then(|| RECONNECTING.to_string());
    if (key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('x') | KeyCode::Char('X')))
        || key.code == KeyCode::F(9)
    {
        request_stop(state);
        return Ok(false);
    }
    match key.code {
        KeyCode::Char('q') => return Ok(true),
        KeyCode::Char('1')
        | KeyCode::Char('2')
        | KeyCode::Char('3')
        | KeyCode::Char('4')
        | KeyCode::Char('5') => {
            if let KeyCode::Char(c) = key.code {
                if let Some(tab) = Tab::from_digit(c) {
                    state.set_tab(tab);
                }
            }
        }
        KeyCode::Tab => state.set_tab(state.tab.next()),
        KeyCode::BackTab => state.set_tab(state.tab.prev()),
        KeyCode::Up | KeyCode::Char('k') => {
            if state.tab == Tab::Network {
                state.move_network_sel(-1);
            } else {
                state.move_sel(-1);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if state.tab == Tab::Network {
                state.move_network_sel(1);
            } else {
                state.move_sel(1);
            }
        }
        KeyCode::Char('r') if state.tab == Tab::Network => {
            // The controller sends the request (`ReconnectJob`), one at a
            // time: while one is out, another `r` changes nothing.
            state.reconnecting = true;
            state.message = Some(RECONNECTING.into());
        }
        KeyCode::Char('R') if state.tab == Tab::Network => {
            let msg = match client::reload_messaging(home).await {
                Ok(Some(res)) if res.error.is_empty() => format!("reloaded ({})", res.state),
                Ok(Some(res)) => format!("reload error: {}", res.error),
                Ok(None) => "daemon is not running".to_string(),
                Err(e) => format!("reload failed: {e}"),
            };
            state.message = Some(msg);
            state.want_refresh = true;
        }
        KeyCode::Char('c') if state.tab == Tab::Network => {
            if let Some(net) = &state.network {
                let devices = crate::intercom::mesh::devices::devices(&net.peers);
                let text = if let Some(device) = devices.get(state.network_sel) {
                    if !device.address().is_empty() {
                        device.address().to_string()
                    } else {
                        device.row.fingerprint.clone()
                    }
                } else if let Some(m) = &net.mesh {
                    m.advertised_addrs
                        .first()
                        .cloned()
                        .unwrap_or_else(|| m.device_fp.clone())
                } else {
                    String::new()
                };
                if text.is_empty() {
                    state.message = Some("nothing to copy".into());
                } else {
                    state.message = Some(copy_notice("network", &text).await);
                }
            }
        }
        KeyCode::Left | KeyCode::Char('h') => state.fold(),
        KeyCode::Right | KeyCode::Char('l') => state.unfold(),
        // The Network tab's cursor stays on PEERS; these scroll REMOTE AGENTS.
        KeyCode::PageUp if state.tab == Tab::Network => state.page_remote(-1),
        KeyCode::PageDown if state.tab == Tab::Network => state.page_remote(1),
        KeyCode::Home | KeyCode::Char('g') if state.tab == Tab::Network => state.scroll_remote(isize::MIN),
        KeyCode::End | KeyCode::Char('G') if state.tab == Tab::Network => state.scroll_remote(isize::MAX),
        KeyCode::PageUp => state.page(-1, 16),
        KeyCode::PageDown => state.page(1, 16),
        KeyCode::Home | KeyCode::Char('g') => state.jump_home(),
        KeyCode::End | KeyCode::Char('G') => state.jump_end(),
        KeyCode::Char('z') => state.toggle_expand_all(),
        KeyCode::Char('a') => state.cycle_scope(),
        KeyCode::Char('s') | KeyCode::Char('>') => state.cycle_sort(false),
        KeyCode::Char('S') | KeyCode::Char('<') => state.cycle_sort(true),
        KeyCode::Char('I') => state.invert_sort(),
        KeyCode::Char('/') => {
            state.filter_editing = true;
            state.message = None;
        }
        KeyCode::Esc if !state.filter.is_empty() => state.set_filter(String::new()),
        KeyCode::Esc if state.events_id.is_some() => {
            state.events_id = None;
            state.recompute_visible();
        }
        KeyCode::Char('v') => {
            // The frontend's own height (`screen_rows`), not the size of
            // whatever terminal the program was started from.
            if crate::top::model::height_class(state.screen_rows) != crate::top::model::HeightClass::Short {
                state.preview = !state.preview;
            } else {
                state.message = Some("preview needs a taller terminal (20+ rows); Enter opens the detail".into());
            }
        }
        KeyCode::Enter => {
            if let Some(d) = open_detail(state) {
                state.detail = Some(d);
            }
        }
        KeyCode::Char('e') => state.jump_events_for_selected(),
        KeyCode::Char('x') => request_stop(state),
        KeyCode::Char('p') | KeyCode::Char(' ') => state.paused = !state.paused,
        KeyCode::Char('+') | KeyCode::Char('=') => state.bump_interval(true),
        KeyCode::Char('-') => state.bump_interval(false),
        KeyCode::Char('?') => state.help = true,
        KeyCode::Char('[') => {
            match adjust_max_load(home, false).await {
                Ok(msg) => state.message = Some(msg),
                Err(e) => state.message = Some(e),
            }
            state.want_refresh = true;
        }
        KeyCode::Char(']') => {
            match adjust_max_load(home, true).await {
                Ok(msg) => state.message = Some(msg),
                Err(e) => state.message = Some(e),
            }
            state.want_refresh = true;
        }
        KeyCode::Char('N') => {
            match nice_or_admit(state, home).await {
                Ok(msg) => state.message = Some(msg),
                Err(e) => state.message = Some(e),
            }
            state.want_refresh = true;
        }
        _ => {}
    }
    Ok(false)
}

async fn adjust_max_load(home: &Path, up: bool) -> Result<String, String> {
    let ncpu = crate::load::ncpu();
    let current = crate::load::max_load(home).map_err(|e| e.to_string())?;
    let next = crate::load::step_max_load(current, ncpu, up);
    crate::load::set_max_load(home, next).map_err(|e| e.to_string())?;
    if let Ok(mut conn) = client::connect_existing(home, &HelloMode::Cli).await {
        let _: Result<UnitOk, String> = conn.roundtrip(RequestKind::CapacityChanged).await;
    }
    Ok(format!("maxLoad {}", next.display()))
}

async fn nice_or_admit(state: &TopState, home: &Path) -> Result<String, String> {
    let Some(id) = state.selected.clone() else {
        return Err("select a running or queued shell".into());
    };
    let queued = state.nodes.get(&id).is_some_and(|n| n.status == "queued(load)");
    let stop = async {
        let mut conn = client::connect_existing(home, &HelloMode::Cli)
            .await
            .map_err(|_| "pi-famulus is not running".to_string())?;
        if queued {
            let _: UnitOk = conn.roundtrip(RequestKind::AdmitQueued { task_id: id.clone() }).await?;
            Ok(format!("admitted {id}"))
        } else {
            let _: UnitOk = conn.roundtrip(RequestKind::ReniceTask { task_id: id.clone() }).await?;
            Ok(format!("reniced {id}"))
        }
    };
    tokio::time::timeout(STOP_TIMEOUT, stop)
        .await
        .unwrap_or_else(|_| Err(format!("{id}: pi-famulus did not answer")))
}

fn request_stop(state: &mut TopState) {
    if let Some(n) = state.selected_is_stoppable_task() {
        state.confirm_stop = Some(n.id.clone());
        state.message = None;
        return;
    }
    match state.selected_node() {
        Some(n) if n.kind == NodeKind::Agent => {
            state.message = Some("Enter opens this subagent; esc twice there aborts its turn".into());
        }
        Some(n) if n.kind == NodeKind::Task => {
            state.message = Some(format!("{} is not running", n.id));
        }
        _ => state.message = Some("select a running sh_/mon_ task to stop".into()),
    }
}

/// The stop runs on the UI loop, so a daemon that never answers must not
/// freeze keys and drawing: give up after a few seconds.
const STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

async fn stop_task(home: &Path, task_id: &str) -> Result<(), String> {
    let stop = async {
        let mut conn = client::connect_existing(home, &HelloMode::Cli)
            .await
            .map_err(|_| "pi-famulus is not running".to_string())?;
        let _: UnitOk = conn
            .roundtrip(RequestKind::Stop {
                task_id: task_id.to_string(),
                reason: Some("tui".into()),
            })
            .await?;
        Ok(())
    };
    tokio::time::timeout(STOP_TIMEOUT, stop)
        .await
        .unwrap_or_else(|_| Err(format!("stop {task_id}: pi-famulus did not answer")))
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        // No guard exists yet to undo raw mode, so undo it here on failure.
        if let Err(e) = execute!(stdout(), EnterAlternateScreen, EnableMouseCapture) {
            let _ = restore();
            return Err(e);
        }
        let prev = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            let _ = restore();
            prev(info);
        }));
        Ok(TerminalGuard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = restore();
    }
}

fn restore() -> io::Result<()> {
    disable_raw_mode()?;
    execute!(stdout(), DisableMouseCapture, LeaveAlternateScreen)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::model::{LogView, TaskInfo};
    use std::collections::HashSet;

    fn log_detail() -> Detail {
        Detail {
            id: "sh_1".into(),
            tab: 0,
            follow: true,
            hold: false,
            scroll: 0,
            title: "sh_1".into(),
            tabs: vec!["output".into(), "stderr".into()],
            body: DetailBody::Log { info: Box::new(TaskInfo::default()), lines: vec![] },
            wrap_len: 100,
            view_h: 9,
            tools_expanded: false,
            open: HashSet::new(),
            hits: Vec::new(),
            log: LogView::default(),
            fold_count: 0,
            cmd_full: false,
            notice: None,
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn agent_detail() -> Detail {
        Detail {
            id: "ch_1".into(),
            tab: 0,
            follow: true,
            hold: false,
            scroll: 0,
            title: "ch_1".into(),
            tabs: Vec::new(),
            body: DetailBody::Conversation(crate::top::model::Chat {
                turns: Vec::new(),
                agent: "worker".into(),
                stats: Vec::new(),
                note: None,
                running: false,
            }),
            wrap_len: 0,
            view_h: 0,
            tools_expanded: false,
            open: HashSet::new(),
            hits: Vec::new(),
            log: LogView::default(),
            fold_count: 0,
            cmd_full: false,
            notice: None,
        }
    }

    #[test]
    fn live_agent_detail_types_sends_and_aborts_on_a_second_esc() {
        let mut state = TopState::new(1_000, None, None);
        state.detail = Some(agent_detail());
        state.composer = Some(crate::top::model::AgentComposer::new("ch_1".into()));
        handle_detail(&mut state, key(KeyCode::Char('h')));
        handle_detail(&mut state, key(KeyCode::Char('i')));
        handle_detail(&mut state, key(KeyCode::Enter));
        assert_eq!(state.pending_live, vec![("prompt".into(), "hi".into())]);
        state.composer.as_mut().unwrap().activity = "running".into();
        state.composer.as_mut().unwrap().input = "more".into();
        handle_detail(&mut state, KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(state.pending_live[1], ("prompt_follow".into(), "more".into()));
        handle_detail(&mut state, key(KeyCode::Esc));
        assert!(state.composer.as_ref().unwrap().esc_armed);
        handle_detail(&mut state, key(KeyCode::Esc));
        assert_eq!(state.pending_live[2].0, "abort");
        assert!(state.detail.is_some(), "abort stays on the conversation");
        state.composer.as_mut().unwrap().input.clear();
        handle_detail(&mut state, key(KeyCode::Char('q')));
        assert!(state.detail.is_none());
    }

    #[test]
    fn slash_types_a_query_tab_flips_mode_and_n_walks_matches() {
        let mut state = TopState::new(1_000, None, None);
        state.detail = Some(log_detail());
        for c in ['/', 'e', 'r', 'r'] {
            handle_detail(&mut state, key(KeyCode::Char(c)));
        }
        let d = state.detail.as_mut().unwrap();
        assert!(d.log.editing && d.log.seek);
        assert_eq!(d.log.query, "err");
        handle_search(d, key(KeyCode::Tab));
        assert!(d.log.filter, "tab flips to filter while typing");
        handle_search(d, key(KeyCode::Enter));
        assert!(!d.log.editing);

        d.log.matches = vec![10, 30, 50];
        handle_detail(&mut state, key(KeyCode::Char('n')));
        let d = state.detail.as_ref().unwrap();
        assert_eq!((d.log.current, d.scroll, d.follow), (1, 27, false));
        handle_detail(&mut state, key(KeyCode::Char('N')));
        handle_detail(&mut state, key(KeyCode::Char('N')));
        assert_eq!(state.detail.as_ref().unwrap().log.current, 2, "N wraps backwards");

        handle_detail(&mut state, key(KeyCode::Esc));
        assert!(state.detail.as_ref().is_some_and(|d| d.log.query.is_empty()), "first esc clears the search");
        handle_detail(&mut state, key(KeyCode::Esc));
        assert!(state.detail.is_none(), "second esc closes");
    }

    #[tokio::test]
    async fn the_preview_key_goes_by_the_frontends_height() {
        let home = std::env::temp_dir();
        // A frontend 12 rows tall, whatever terminal the program was
        // started from: no room for the preview.
        let mut state = TopState::new(1_000, None, None);
        state.screen_rows = 12;
        handle_key(&mut state, key(KeyCode::Char('v')), &home).await.unwrap();
        assert!(!state.preview, "a short frontend has no room for the preview");
        assert!(state.message.as_deref().is_some_and(|m| m.contains("taller")), "{:?}", state.message);
        // A tall one, likewise whatever the launching terminal is.
        state.screen_rows = 40;
        handle_key(&mut state, key(KeyCode::Char('v')), &home).await.unwrap();
        assert!(state.preview && state.message.is_none(), "a tall frontend shows it");
        handle_key(&mut state, key(KeyCode::Char('v')), &home).await.unwrap();
        assert!(!state.preview, "v again hides it");
        // At the boundary: 19 rows is short, 20 is not.
        state.screen_rows = 19;
        handle_key(&mut state, key(KeyCode::Char('v')), &home).await.unwrap();
        assert!(!state.preview);
        state.screen_rows = 20;
        handle_key(&mut state, key(KeyCode::Char('v')), &home).await.unwrap();
        assert!(state.preview);
    }

    #[tokio::test]
    async fn brackets_persist_max_load_and_n_reports_missing_selection() {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-top-load-{}-{}",
            std::process::id(),
            crate::proto::now_ms()
        ));
        let _ = std::fs::create_dir_all(&home);
        let mut state = TopState::new(1_000, None, None);
        assert!(!handle_key(&mut state, key(KeyCode::Char(']')), &home).await.unwrap());
        assert!(state.message.as_deref().unwrap_or("").starts_with("maxLoad"));
        let setting = crate::load::max_load(&home).unwrap();
        assert!(matches!(setting, crate::load::MaxLoadSetting::Value(_)));
        assert!(!handle_key(&mut state, key(KeyCode::Char('N')), &home).await.unwrap());
        assert_eq!(state.message.as_deref(), Some("select a running or queued shell"));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// `r` on the Network tab asks what `mesh reconnect` asks, and shows the
    /// same line: with no daemon, that there is none.
    #[tokio::test]
    async fn the_reconnect_key_says_when_no_daemon_is_running() {
        // A short name: the socket path in this home has to fit the 103
        // bytes macOS allows, of which its temporary directory takes 49.
        let home = std::env::temp_dir().join(format!(
            "pft-rk-{}-{}",
            std::process::id(),
            crate::proto::now_ms() % 100_000
        ));
        let mut state = TopState::new(1_000, None, None);
        state.set_tab(Tab::Network);
        assert!(!handle_key(&mut state, key(KeyCode::Char('r')), &home).await.unwrap());
        // The controller sends what the key asked for and shows the answer
        // (`settle`, `wait`). Its collector and lease are left out here:
        // they have their own reasons to look at the home.
        assert!(state.reconnecting);
        let mut job = ReconnectJob::start(&home);
        let line = (&mut job.task).await;
        ReconnectJob::finish(&mut state, line);
        assert_eq!(
            state.message.as_deref(),
            Some("pi-famulus daemon is not running; start it with 'pi-famulus serve'")
        );
        assert!(!home.exists(), "the key created a home or started a daemon");
    }

    /// `r` on the Network tab against a manager on the home's socket, driven
    /// as a frontend drives the controller. Unix: the tests bind that socket
    /// the way a manager does there.
    #[cfg(unix)]
    mod reconnect_key {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        const ALL: &[&str] = &["hello", "network_status", "messaging_reconnect"];

        /// A manager that answers the requests whose type is in `answers` (a
        /// reconnect with `refusal`, if there is one) and reads every other
        /// request without answering it, as one that has stopped working does.
        struct Manager {
            home: std::path::PathBuf,
            /// Reconnect requests read so far.
            asked: Arc<AtomicUsize>,
            /// Connections that asked for a reconnect and have closed since.
            hung_up: Arc<AtomicUsize>,
            serving: tokio::task::JoinHandle<()>,
        }

        /// One peer waiting to be dialled again and a relay link that retries.
        fn network() -> crate::proto::NetworkStatusOk {
            crate::proto::NetworkStatusOk {
                peers: vec![crate::proto::PeerDetailStatus {
                    fingerprint: "aa".into(),
                    address: "10.0.0.2:7447".into(),
                    state: "backoff".into(),
                    ..Default::default()
                }],
                relay: Some(crate::proto::RelayDetailStatus {
                    url: "wss://relay.example/relay/v1".into(),
                    state: "retrying".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }
        }

        impl Manager {
            async fn start(tag: &str, answers: &'static [&'static str], refusal: Option<&'static str>) -> Manager {
                let home = std::env::temp_dir().join(format!("pft-{tag}-{}-{}", std::process::id(), crate::proto::now_ms()));
                std::fs::create_dir_all(&home).unwrap();
                let listener = crate::ipc::bind(&home).await.unwrap();
                let (asked, hung_up) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
                let counters = (asked.clone(), hung_up.clone());
                let serving = tokio::spawn(async move {
                    while let Ok(stream) = listener.accept().await {
                        let (asked, hung_up) = counters.clone();
                        tokio::spawn(async move {
                            let (mut rd, mut wr) = tokio::io::split(stream);
                            let mut reconnect = false;
                            while let Ok(Some(frame)) = crate::proto::read_frame(&mut rd).await {
                                let request: serde_json::Value = serde_json::from_slice(&frame).unwrap();
                                let kind = request["type"].as_str().unwrap_or_default();
                                if kind == "messaging_reconnect" {
                                    reconnect = true;
                                    asked.fetch_add(1, Ordering::SeqCst);
                                }
                                if !answers.contains(&kind) {
                                    continue;
                                }
                                let mut answer = match (kind, refusal) {
                                    ("hello", _) => serde_json::json!({
                                        "version": "test", "pid": 1, "started_at": 0, "protocol": crate::proto::PROTOCOL,
                                    }),
                                    ("network_status", _) => serde_json::to_value(network()).unwrap(),
                                    ("messaging_reconnect", Some(why)) => serde_json::json!({
                                        "error": {"code": "E_INTERCOM_DISABLED", "message": why},
                                    }),
                                    _ => serde_json::json!({}),
                                };
                                let ok = answer.get("error").is_none();
                                answer["v"] = crate::proto::PROTO_VERSION.into();
                                answer["id"] = request["id"].clone();
                                answer["ok"] = ok.into();
                                if crate::proto::write_frame(&mut wr, &crate::proto::encode(&answer)).await.is_err() {
                                    break;
                                }
                            }
                            if reconnect {
                                hung_up.fetch_add(1, Ordering::SeqCst);
                            }
                        });
                    }
                });
                Manager { home, asked, hung_up, serving }
            }

            fn asked(&self) -> usize {
                self.asked.load(Ordering::SeqCst)
            }
        }

        impl Drop for Manager {
            fn drop(&mut self) {
                self.serving.abort();
                let _ = std::fs::remove_dir_all(&self.home);
            }
        }

        /// A frontend on the Network tab of `manager`'s home.
        async fn on_network_tab(manager: &Manager) -> Controller {
            let mut ctl = Controller::start(&manager.home, 1_000, None, None, None);
            assert!(!key_now(&mut ctl, KeyCode::Char('5')).await);
            assert_eq!(ctl.state().tab, Tab::Network);
            ctl
        }

        /// Hands the key to the controller, which must take it without
        /// waiting for the daemon. True when the key quits.
        async fn key_now(ctl: &mut Controller, code: KeyCode) -> bool {
            tokio::time::timeout(Duration::from_secs(2), ctl.input(Input::Key(key(code))))
                .await
                .unwrap_or_else(|_| panic!("{code:?} waited for the daemon"))
                .unwrap()
        }

        /// What a frontend does between two frames, until `done` or `limit`:
        /// start what the keys asked for, then wait for the next change.
        async fn frames(ctl: &mut Controller, limit: Duration, done: impl Fn(&TopState) -> bool) -> bool {
            let end = tokio::time::Instant::now() + limit;
            loop {
                ctl.settle();
                if done(ctl.state()) {
                    return true;
                }
                if tokio::time::Instant::now() >= end {
                    return false;
                }
                let _ = tokio::time::timeout(Duration::from_millis(20), ctl.wait()).await;
            }
        }

        /// The bottom line of the frame a 100x24 frontend draws now.
        fn footer(ctl: &mut Controller) -> String {
            let mut term = Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
            term.draw(|f| ui::draw(f, ctl.state_mut())).unwrap();
            let buf = term.backend().buffer();
            (0..100).map(|x| buf[(x, 23)].symbol()).collect()
        }

        /// The key used to wait for the daemon's answers on the loop that
        /// draws and reads keys, up to 30s for each of three requests. Until
        /// then nothing was drawn, and every key pressed meanwhile, `q` and
        /// ctrl-c included, waited behind it. Here the manager takes the
        /// request and never answers it.
        #[tokio::test]
        async fn a_reconnect_the_daemon_sits_on_leaves_the_screen_drawing_and_taking_keys() {
            let manager = Manager::start("held", &["hello", "network_status"], None).await;
            let mut ctl = on_network_tab(&manager).await;
            assert!(!key_now(&mut ctl, KeyCode::Char('r')).await);
            assert!(
                frames(&mut ctl, Duration::from_secs(10), |_| manager.asked() == 1).await,
                "the request was not sent"
            );
            assert!(footer(&mut ctl).contains("reconnecting…"), "{}", footer(&mut ctl));
            // Other keys are taken while the request is out, and the tab goes
            // on saying that it is.
            assert!(!key_now(&mut ctl, KeyCode::Char('1')).await);
            assert_eq!(ctl.state().tab, Tab::Tree);
            assert!(!key_now(&mut ctl, KeyCode::Char('5')).await);
            assert!(footer(&mut ctl).contains("reconnecting…"), "{}", footer(&mut ctl));
            // A second `r` does not ask again while the first is out.
            assert!(!key_now(&mut ctl, KeyCode::Char('r')).await);
            assert!(
                !frames(&mut ctl, Duration::from_millis(300), |_| manager.asked() > 1).await,
                "a second request was sent while the first was out"
            );
            // `q` quits at once, and the request is given up with the
            // frontend: the manager sees its connection close.
            assert!(key_now(&mut ctl, KeyCode::Char('q')).await);
            drop(ctl);
            tokio::time::timeout(Duration::from_secs(5), async {
                while manager.hung_up.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the request outlived the frontend that sent it");
        }

        /// The request ends with the line `mesh reconnect` prints, or with
        /// why nothing was reconnected. After that `r` asks again.
        #[tokio::test]
        async fn a_reconnect_ends_with_the_line_mesh_reconnect_prints() {
            let manager = Manager::start("ok", ALL, None).await;
            let mut ctl = on_network_tab(&manager).await;
            let line = "reconnect requested for 1 mesh peer (0 connected) and the relay (retrying)";
            for asked in 1..=2 {
                assert!(!key_now(&mut ctl, KeyCode::Char('r')).await);
                assert!(
                    frames(&mut ctl, Duration::from_secs(10), |state| state.message.as_deref() == Some(line)).await,
                    "{:?}",
                    ctl.state().message
                );
                assert_eq!(manager.asked(), asked);
                // The line lasts until the next key, as every message does.
                assert!(!key_now(&mut ctl, KeyCode::Down).await);
                assert_eq!(ctl.state().message, None);
            }
            drop(ctl);

            let refusing = Manager::start("no", ALL, Some("mesh is inactive; there is nothing to reconnect")).await;
            let mut ctl = on_network_tab(&refusing).await;
            assert!(!key_now(&mut ctl, KeyCode::Char('r')).await);
            let why = "cannot reconnect: mesh is inactive; there is nothing to reconnect";
            assert!(
                frames(&mut ctl, Duration::from_secs(10), |state| state.message.as_deref() == Some(why)).await,
                "{:?}",
                ctl.state().message
            );
        }

        /// A manager that answers nothing at all, not even the hello: the
        /// request is given up, and the line says after how long.
        #[tokio::test(start_paused = true)]
        async fn a_reconnect_gives_up_on_a_daemon_that_never_answers_and_says_after_how_long() {
            let manager = Manager::start("mute", &[], None).await;
            let mut ctl = on_network_tab(&manager).await;
            assert!(!key_now(&mut ctl, KeyCode::Char('r')).await);
            let began = tokio::time::Instant::now();
            let ended = |state: &TopState| state.message.as_deref().is_some_and(|line| line != "reconnecting…");
            assert!(frames(&mut ctl, Duration::from_secs(60), ended).await, "still waiting after 60s");
            assert_eq!(
                ctl.state().message.as_deref(),
                Some("reconnect timed out: the daemon did not answer within 10s")
            );
            let waited = began.elapsed();
            assert!(waited >= Duration::from_secs(10) && waited < Duration::from_secs(11), "{waited:?}");
        }
    }

    #[tokio::test]
    async fn ctrl_c_quits_from_a_detail_and_messages_clear_on_the_next_key() {
        let home = std::env::temp_dir();
        let mut state = TopState::new(1_000, None, None);
        state.detail = Some(log_detail());
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(handle_key(&mut state, ctrl_c, &home).await.unwrap());
        state.detail = None;
        state.message = Some("stopped sh_x".into());
        assert!(!handle_key(&mut state, key(KeyCode::Down), &home).await.unwrap());
        assert_eq!(state.message, None);
    }

    #[tokio::test]
    async fn copy_keys_queue_the_full_command_and_selected_stream_without_blocking_quit() {
        let home = std::env::temp_dir();
        let mut state = TopState::new(1_000, None, None);
        let mut detail = log_detail();
        if let DetailBody::Log { info, .. } = &mut detail.body {
            info.command = "printf '你好'\necho second line\n".into();
            info.output = "/tmp/sh_1.output".into();
            info.stderr = "/tmp/sh_1.stderr".into();
        }
        state.detail = Some(detail);
        assert!(!handle_key(&mut state, key(KeyCode::Char('c')), &home).await.unwrap());
        let request = state.pending_copy.take().unwrap();
        assert_eq!(request.detail_id, "sh_1");
        assert_eq!(request.what, "command");
        assert_eq!(request.text, "printf '你好'\necho second line\n");
        assert_eq!(state.detail.as_ref().unwrap().notice.as_deref(), Some("copying command…"));
        assert!(!handle_key(&mut state, key(KeyCode::Char('p')), &home).await.unwrap());
        let request = state.pending_copy.take().unwrap();
        assert_eq!((request.what, request.text.as_str()), ("stdout path", "/tmp/sh_1.output"));
        handle_key(&mut state, key(KeyCode::Char('2')), &home).await.unwrap();
        handle_key(&mut state, key(KeyCode::Char('p')), &home).await.unwrap();
        let request = state.pending_copy.take().unwrap();
        assert_eq!((request.what, request.text.as_str()), ("stderr path", "/tmp/sh_1.stderr"));
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(handle_key(&mut state, ctrl_c, &home).await.unwrap());
        assert!(state.pending_copy.is_none());
    }

    #[tokio::test]
    async fn copy_completion_does_not_overwrite_dismissed_notices_or_another_detail() {
        let mut state = TopState::new(1_000, None, None);
        let mut detail = log_detail();
        detail.notice = Some("copying command…".into());
        state.detail = Some(detail);
        let job = CopyJob {
            detail_id: "sh_1".into(),
            pending_notice: "copying command…".into(),
            task: tokio::spawn(std::future::pending()),
        };
        job.apply(&mut state, "copied command to clipboard".into());
        assert_eq!(state.detail.as_ref().unwrap().notice.as_deref(), Some("copied command to clipboard"));
        handle_detail(&mut state, key(KeyCode::Down));
        job.apply(&mut state, "late completion".into());
        assert!(state.detail.as_ref().unwrap().notice.is_none());
        let d = state.detail.as_mut().unwrap();
        d.id = "sh_2".into();
        d.notice = Some("copying command…".into());
        job.apply(&mut state, "another late completion".into());
        assert_eq!(state.detail.as_ref().unwrap().notice.as_deref(), Some("copying command…"));
    }

    #[test]
    fn typing_c_and_p_in_search_does_not_copy() {
        let mut state = TopState::new(1_000, None, None);
        state.detail = Some(log_detail());
        for ch in ['/', 'c', 'p'] {
            handle_detail(&mut state, key(KeyCode::Char(ch)));
        }
        assert_eq!(state.detail.as_ref().unwrap().log.query, "cp");
        assert!(state.pending_copy.is_none());
    }

    #[test]
    fn number_keys_and_tab_clicks_switch_streams() {
        let mut state = TopState::new(1_000, None, None);
        let mut d = log_detail();
        d.follow = false;
        d.scroll = 40;
        d.log.tab_y = 5;
        d.log.tab_hits = vec![(2, 12, 0), (12, 22, 1)];
        state.detail = Some(d);
        handle_mouse_click(&mut state, 15, 5);
        let d = state.detail.as_ref().unwrap();
        assert_eq!((d.tab, d.scroll, d.follow), (1, 0, true), "a new stream starts at its live end");
        handle_detail(&mut state, key(KeyCode::Char('1')));
        assert_eq!(state.detail.as_ref().unwrap().tab, 0);
        handle_detail(&mut state, key(KeyCode::Char('3')));
        assert_eq!(state.detail.as_ref().unwrap().tab, 0, "no third tab");
    }
}
