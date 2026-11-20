//! The engine: playlists, sessions, overrides and level control, and the schedule of pulses sent to the box.
//!
//! One task owns all of it and everything arrives as a message, so nothing needs a lock. Time is passed in, which lets the
//! tests run minutes of playback instantly. Behaviour follows `docs/RESEARCH.md` (sections 4, 6.3 and 6.7 to 6.10).
//!
//! How playback reaches the box: pulse frames are queued about two seconds ahead of the *play cursor* (the playlist's
//! position as shown), in one-second segments. Pausing and stopping clear the channel's queue. Levels are steered with
//! relative `AddIntensity` steps (V4 has no absolute set except 0), and they only move when *we* change the goal, so a
//! turn of the wheel on the box is adopted as the new base level rather than fought.

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{debug, info, warn};

use crate::{
    buttons::ButtonAction,
    config::{Config, ConfigDir, OverrideMode, OvForm},
    model::*,
    protocol,
    store::{Library, SavedChannel, SavedOverride, SavedPlaylist, SavedSession, Workspace, save_workspace},
    wave,
};

/// How often the app is pinged while it is attached.
const PING_EVERY: Duration = Duration::from_secs(3);
/// Silence from the app for this long is shown as "not responding".
const PING_STALL: Duration = Duration::from_secs(6);
/// How many ping times the average and the maximum are taken over.
const PING_KEEP: usize = 10;

/// How far ahead of the play cursor frames are queued on the box.
const LOOKAHEAD_MS: i64 = 2000;
/// Frames per `device.op` while playing a playlist (one second).
const SEGMENT_FRAMES: usize = 10;
/// Frames per `device.op` for an override waveform (ten seconds).
const OVERRIDE_CHUNK_FRAMES: usize = 100;
/// A clock never advances by more than this in one step, so a stalled machine does not leap forward.
const MAX_DT_MS: u64 = 500;
/// A level step the app never answers is given up on after this long.
const STEP_TIMEOUT: Duration = Duration::from_millis(1500);
/// The app answered a level step but the box's level did not change (it is capped): wait this long for a late report
/// before judging it. The next step is never sent from a level the box has not yet reported, because two steps for one
/// change would overshoot, and only the box's own limit of 200 would stop that, not our max intensity.
const AFTER_ANSWER: Duration = Duration::from_millis(600);
/// Level steps tried toward one goal before accepting that the box is capping it.
const MAX_ATTEMPTS: u32 = 3;

// ---------- messages ----------

/// Events from the relay connection.
#[derive(Debug)]
pub enum NetEvent {
    Hello(String),
    Closed,
    Attached(String),
    Detached(String),
    Data { client: String, data: Value },
}

pub enum EngineMsg {
    /// A command from the web page, `{ "cmd": ..., "arg": {...} }`.
    Ui(Value),
    Net(NetEvent),
    Shutdown,
}

/// What the web layer needs from the engine.
#[derive(Clone)]
pub struct EngineHandle {
    pub tx: mpsc::UnboundedSender<EngineMsg>,
    /// Every `state` and `tick` message, as JSON text.
    pub events: broadcast::Sender<Arc<str>>,
    /// The latest full `state` message, for a page that has just connected.
    pub latest: watch::Receiver<Arc<str>>,
}

/// Where the app-facing address and Wi-Fi details come from (shown on the pairing card).
#[derive(Clone, Debug, Default)]
pub struct Pairing {
    /// `ws://host:port/v4`, without the `tid` query.
    pub ws_base: String,
    pub iface: String,
    pub ip: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", content = "arg", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum Command {
    Play { ch: Option<ChSel> },
    Pause { ch: Option<ChSel> },
    Halt { ch: Option<ChSel> },
    Next { ch: Option<ChSel> },
    Prev { ch: Option<ChSel> },
    Jump { ch: Ch, index: usize },
    Mode { ch: Option<ChSel>, mode: Mode },
    Add { ch: Option<ChSel>, wf: String, dur: u32, level: Option<i32> },
    Remove { ch: Ch, id: String },
    Move { ch: Ch, id: String, to: usize },
    Update { ch: Ch, id: String, dur: Option<u32>, level: Option<i32> },
    Clear { ch: Option<ChSel> },
    Save { ch: Ch, name: String },
    Load { ch: Ch, name: String },
    SaveSession { name: String },
    LoadSession { name: String },
    SaveOverride { name: String, ch: Option<ChSel>, delta: i32, dur: u32, wf: String, every: Option<u32>, times: Option<u32> },
    DeleteSaved { kind: String, name: String },
    SessionStart {},
    SessionPause {},
    SessionStop {},
    SessionLength { length: u32 },
    Override { ch: Option<ChSel>, delta: i32, dur: u32, wf: String, every: Option<u32>, times: Option<u32> },
    CancelOverride { ch: Option<ChSel> },
    Intensity { ch: Ch, target: u32 },
    Bump { ch: Ch, delta: i32 },
    StopAll {},
    SetCeiling { value: u32 },
    SetPrefs { theme: Option<String>, lib_dur: Option<u32>, ov_form: Option<OvForm> },
    /// What one of the app's ten buttons does; no action clears it.
    SetButton { n: usize, action: Option<ButtonAction> },
    /// Sent by the design preview only; ignored here.
    SetLink {},
    SetSpeed {},
}

// ---------- playlist ----------

fn shuffle(v: &mut [usize]) {
    for i in (1..v.len()).rev() {
        let j = (rand::random::<u64>() % (i as u64 + 1)) as usize;
        v.swap(i, j);
    }
}

#[derive(Clone, Debug)]
struct SendCursor {
    /// Which pass (0 is the one the play cursor is in) and position within it.
    pass: usize,
    cursor: usize,
    pos_ms: u64,
    /// A "once" playlist has had all its frames sent.
    exhausted: bool,
}

struct Playlist {
    items: Vec<Item>,
    mode: Mode,
    status: PlStatus,
    /// The play order: the current pass, then the next one (empty for "once").
    passes: Vec<Vec<usize>>,
    cursor: usize,
    /// Position within the current item.
    pos_ms: u64,
    name: Option<String>,
    dirty: bool,
    /// An override is running on this channel.
    held: bool,
    send: SendCursor,
    /// Milliseconds of frames queued on the box beyond the play cursor.
    queued_ms: i64,
}

impl Playlist {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            mode: Mode::Loop,
            status: PlStatus::Stopped,
            passes: vec![Vec::new()],
            cursor: 0,
            pos_ms: 0,
            name: None,
            dirty: false,
            held: false,
            send: SendCursor { pass: 0, cursor: 0, pos_ms: 0, exhausted: false },
            queued_ms: 0,
        }
    }

    fn index(&self) -> usize {
        self.passes.first().and_then(|p| p.get(self.cursor)).copied().unwrap_or(0)
    }

    fn cur(&self) -> Option<&Item> {
        self.passes.first().and_then(|p| p.get(self.cursor)).and_then(|&i| self.items.get(i))
    }

    fn cur_id(&self) -> Option<String> {
        self.cur().map(|i| i.id.clone())
    }

    fn make_pass(&self, avoid_first: Option<usize>) -> Vec<usize> {
        let n = self.items.len();
        let mut o: Vec<usize> = (0..n).collect();
        if self.mode == Mode::Shuffle {
            shuffle(&mut o);
            // a shuffled pass does not start with the item that has just ended
            if n > 1 && Some(o[0]) == avoid_first {
                let k = 1 + (rand::random::<u64>() % (n as u64 - 1)) as usize;
                o.swap(0, k);
            }
        }
        o
    }

    /// Makes sure pass number `upto` exists (not for "once").
    fn ensure_passes(&mut self, upto: usize) {
        if self.mode == Mode::Once || self.items.is_empty() {
            return;
        }
        while self.passes.len() <= upto {
            let last = self.passes.last().and_then(|p| p.last()).copied();
            let next = self.make_pass(last);
            self.passes.push(next);
        }
    }

    /// Recomputes the play order after the items or mode change, keeping `keep` as the current item.
    fn rebuild(&mut self, keep: Option<String>) {
        let n = self.items.len();
        if n == 0 {
            self.passes = vec![Vec::new()];
            self.cursor = 0;
            return;
        }
        let cur = keep
            .and_then(|id| self.items.iter().position(|i| i.id == id))
            .unwrap_or_else(|| self.index().min(n - 1));
        if self.mode == Mode::Shuffle {
            let mut rest: Vec<usize> = (0..n).filter(|&i| i != cur).collect();
            shuffle(&mut rest);
            let mut first = vec![cur];
            first.extend(rest);
            self.passes = vec![first];
            self.cursor = 0;
        } else {
            self.passes = vec![(0..n).collect()];
            self.cursor = cur;
        }
        self.ensure_passes(1);
    }

    /// Back to the start, stopped. A shuffled playlist starts from a fresh random order.
    fn restart(&mut self) {
        self.status = PlStatus::Stopped;
        self.pos_ms = 0;
        let n = self.items.len();
        if n == 0 {
            self.passes = vec![Vec::new()];
            self.cursor = 0;
        } else {
            self.passes = vec![self.make_pass(None)];
            self.cursor = 0;
            self.ensure_passes(1);
        }
        self.reset_send();
    }

    /// Moves to the next item. False when a "once" playlist has played everything.
    fn advance(&mut self) -> bool {
        self.pos_ms = 0;
        if self.cursor + 1 < self.passes[0].len() {
            self.cursor += 1;
            return true;
        }
        if self.mode == Mode::Once {
            return false;
        }
        self.ensure_passes(1);
        self.passes.remove(0);
        self.cursor = 0;
        self.send.pass = self.send.pass.saturating_sub(1);
        self.ensure_passes(1);
        true
    }

    /// Where frames are sent from: the play cursor.
    fn reset_send(&mut self) {
        self.send = SendCursor { pass: 0, cursor: self.cursor, pos_ms: self.pos_ms / wave::FRAME_MS * wave::FRAME_MS, exhausted: false };
        self.queued_ms = 0;
    }

    /// The next `n` frames to send, advancing the send cursor.
    fn take_frames(&mut self, n: usize) -> Vec<String> {
        let mut out = Vec::with_capacity(n);
        while out.len() < n && !self.send.exhausted {
            let idx = self.passes.get(self.send.pass).and_then(|p| p.get(self.send.cursor)).copied();
            let Some(item) = idx.and_then(|i| self.items.get(i)) else {
                self.send.exhausted = true;
                break;
            };
            let Some(w) = wave::get(&item.wf) else {
                warn!("unknown waveform {}; skipping the rest of this playlist", item.wf);
                self.send.exhausted = true;
                break;
            };
            let dur_ms = item.dur as u64 * 1000;
            out.push(w.frame_at(self.send.pos_ms).to_string());
            self.send.pos_ms += wave::FRAME_MS;
            if self.send.pos_ms >= dur_ms {
                self.send.pos_ms = 0;
                self.send.cursor += 1;
                if self.send.cursor >= self.passes[self.send.pass].len() {
                    if self.mode == Mode::Once {
                        self.send.exhausted = true;
                    } else {
                        self.send.pass += 1;
                        self.send.cursor = 0;
                        let pass = self.send.pass;
                        self.ensure_passes(pass);
                    }
                }
            }
        }
        out
    }

    fn total_ms(&self) -> u64 {
        self.items.iter().map(|i| i.dur as u64 * 1000).sum()
    }
}

// ---------- override, session, channel ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OvPhase {
    Active,
    Waiting,
}

struct Override {
    wf: String,
    delta: i32,
    dur_ms: u64,
    every_ms: u64,
    times: u32,
    run_index: u32,
    phase: OvPhase,
    elapsed_ms: u64,
    next_in_ms: u64,
    /// The change actually applied: `delta` limited so the level stays between 0 and the max.
    applied: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessStatus {
    Stopped,
    Running,
    Paused,
    Finished,
}

impl SessStatus {
    fn name(self) -> &'static str {
        match self {
            SessStatus::Stopped => "stopped",
            SessStatus::Running => "running",
            SessStatus::Paused => "paused",
            SessStatus::Finished => "finished",
        }
    }
}

struct Session {
    name: Option<String>,
    dirty: bool,
    length_s: u32,
    status: SessStatus,
    elapsed_ms: u64,
}

#[derive(Default)]
struct Chan {
    /// What the person set. Never saved.
    base: u32,
    /// What the box last reported.
    level: Option<u32>,
    /// The base level has been taken from the box since it connected.
    adopted: bool,
    /// The goal the level is converging to (or has reached).
    goal_sent: Option<u32>,
    reached: bool,
    attempts: u32,
    limited: bool,
    /// When the last level step was sent and is still waiting to show up in the box's level.
    inflight: Option<Instant>,
    /// The app has answered that step.
    answered: bool,
}

impl Chan {
    fn reset_link(&mut self) {
        self.level = None;
        self.adopted = false;
        self.goal_sent = None;
        self.reached = false;
        self.attempts = 0;
        self.limited = false;
        self.inflight = None;
        self.answered = false;
    }
}

enum Pending {
    Step(Ch),
    Devices,
    /// A ping to the app, and when it was sent.
    Ping(Instant),
}

/// How the app answers pings: the round trip, and whether it has gone quiet.
#[derive(Default)]
struct PingStats {
    /// When the last ping was sent, and its request id while no reply has come.
    sent: Option<Instant>,
    req: Option<String>,
    attached: Option<Instant>,
    last_reply: Option<Instant>,
    /// Milliseconds of the latest replies, newest last.
    recent: VecDeque<u32>,
    /// Seconds since the last reply, once that is long enough to show.
    stalled: Option<u64>,
}

/// The last tap on one of the app's buttons, for the page to announce.
struct Press {
    seq: u64,
    button: u64,
    text: String,
    ok: bool,
}

#[derive(Clone, Debug)]
struct Device {
    slot_id: String,
    name: String,
    kind: String,
    props: Value,
    slot_state: Value,
}

struct Client {
    id: String,
    devices: Vec<Device>,
}

#[derive(Clone, Debug, PartialEq)]
struct Active {
    client: String,
    slot: String,
}

// ---------- the engine ----------

pub struct Engine {
    /// The settings in effect this run, including anything given on the command line.
    cfg: Config,
    /// What config.json holds. Only this is written back, so a command-line flag never ends up in the file.
    saved: Config,
    dir: ConfigDir,
    library: Library,
    pairing: Pairing,

    controller_id: Option<String>,
    clients: Vec<Client>,
    active: Option<Active>,
    pending: HashMap<String, Pending>,
    next_req: u64,
    next_item: u64,

    chans: [Chan; 2],
    lists: [Playlist; 2],
    ovs: [Option<Override>; 2],
    session: Session,

    ping: PingStats,
    press: Option<Press>,
    press_seq: u64,

    out: mpsc::UnboundedSender<Value>,
    events: broadcast::Sender<Arc<str>>,
    latest: watch::Sender<Arc<str>>,

    last: Instant,
    last_tick_emit: Instant,
    last_ws_save: Instant,
    dirty: bool,
    ws_dirty: bool,
}

impl Engine {
    // Everything the engine needs to start; a struct would only move the same eight things around.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: Config,
        saved: Config,
        dir: ConfigDir,
        library: Library,
        workspace: &Workspace,
        pairing: Pairing,
        out: mpsc::UnboundedSender<Value>,
        now: Instant,
    ) -> (Self, EngineHandle, mpsc::UnboundedReceiver<EngineMsg>) {
        let (events, _) = broadcast::channel(64);
        let (latest, latest_rx) = watch::channel::<Arc<str>>(Arc::from(""));
        let (tx, rx) = mpsc::unbounded_channel();
        let mut e = Engine {
            cfg,
            saved,
            dir,
            library,
            pairing,
            controller_id: None,
            clients: Vec::new(),
            active: None,
            pending: HashMap::new(),
            next_req: 0,
            next_item: 0,
            chans: [Chan::default(), Chan::default()],
            lists: [Playlist::new(), Playlist::new()],
            ovs: [None, None],
            session: Session { name: None, dirty: false, length_s: workspace.session.length, status: SessStatus::Stopped, elapsed_ms: 0 },
            ping: PingStats::default(),
            press: None,
            press_seq: 0,
            out,
            events: events.clone(),
            latest,
            last: now,
            last_tick_emit: now,
            last_ws_save: now,
            dirty: true,
            ws_dirty: false,
        };
        for (ch, w) in [(Ch::A, &workspace.a), (Ch::B, &workspace.b)] {
            e.fill(ch, w.mode, &w.items);
            e.lists[ch.idx()].name = w.name.clone();
        }
        e.session.name = workspace.session.name.clone();
        e.session.length_s = workspace.session.length.min(MAX_SESSION_SECS);
        e.refresh_dirty();
        e.emit_state();
        (e, EngineHandle { tx, events, latest: latest_rx }, rx)
    }

    // ---------- entry points ----------

    pub fn handle(&mut self, msg: EngineMsg, now: Instant) {
        self.advance(now);
        match msg {
            EngineMsg::Ui(v) => self.command(v, now),
            EngineMsg::Net(ev) => self.net(ev, now),
            EngineMsg::Shutdown => {}
        }
        self.after(now);
    }

    pub fn tick(&mut self, now: Instant) {
        self.advance(now);
        self.after(now);
    }

    /// Writes the workspace one last time.
    pub fn shutdown(&mut self) {
        self.save_workspace_now();
    }

    // ---------- derived state ----------

    fn max(&self) -> u32 {
        self.cfg.max_intensity
    }

    /// The highest level the app says a channel can have (`slotState.channelX.intensityMax`), if it says. A report of 0
    /// is taken as "not known yet", since a cap of 0 would make the channel unusable.
    fn device_cap(&self, ch: Ch) -> Option<u32> {
        let key = if ch == Ch::A { "channelA" } else { "channelB" };
        let v = self.active_device()?.slot_state.get(key)?.get("intensityMax")?.as_u64()?;
        (v > 0).then(|| v.min(HARDWARE_MAX as u64) as u32)
    }

    /// The most a channel is ever asked for: the server's max intensity, or the app's own limit if that is lower.
    fn cap(&self, ch: Ch) -> u32 {
        self.max().min(self.device_cap(ch).unwrap_or(u32::MAX))
    }

    fn ready(&self) -> bool {
        self.active.is_some()
    }

    fn link(&self) -> &'static str {
        if self.controller_id.is_none() || self.clients.is_empty() {
            "waiting"
        } else if self.active.is_none() {
            "attached"
        } else {
            "ready"
        }
    }

    fn clamp_level(&self, ch: Ch, v: i64) -> u32 {
        v.clamp(0, self.cap(ch) as i64) as u32
    }

    /// What the channel outputs with no override: the base level plus the level of the item that is playing.
    fn plain_target(&self, ch: Ch) -> u32 {
        let p = &self.lists[ch.idx()];
        let off = match p.cur() {
            Some(it) if p.status == PlStatus::Playing || p.held => it.level as i64,
            _ => 0,
        };
        self.clamp_level(ch, self.chans[ch.idx()].base as i64 + off)
    }

    /// The level the controller steers the box toward. None while the app's own temporary change is in effect.
    fn goal(&self, ch: Ch) -> Option<u32> {
        match &self.ovs[ch.idx()] {
            Some(o) if o.phase == OvPhase::Active => match self.cfg.override_mode {
                OverrideMode::Temp => None,
                OverrideMode::Step => Some(self.clamp_level(ch, self.plain_target(ch) as i64 + o.applied as i64)),
            },
            _ => Some(self.plain_target(ch)),
        }
    }

    fn any_held(&self) -> bool {
        self.lists.iter().any(|p| p.held)
    }

    fn any_advancing(&self) -> bool {
        self.lists.iter().any(|p| !p.items.is_empty() && p.status == PlStatus::Playing && !p.held)
    }

    fn busy(&self) -> bool {
        self.lists.iter().any(|p| p.status == PlStatus::Playing)
            || self.ovs.iter().any(Option::is_some)
            || self.session.status == SessStatus::Running
    }

    fn new_item_id(&mut self) -> String {
        self.next_item += 1;
        format!("i{}", self.next_item)
    }

    // ---------- sending ----------

    fn frame(&self, client: &str, data: Value) -> Value {
        json!({ "type": "message", "clientId": client, "data": data })
    }

    fn send_to(&mut self, client: &str, method: &str, data: Option<Value>, pending: Option<Pending>) {
        self.next_req += 1;
        let id = self.next_req.to_string();
        if let Some(p) = pending {
            self.pending.insert(id.clone(), p);
        }
        let f = self.frame(client, protocol::request(&id, method, data));
        let _ = self.out.send(f);
    }

    /// Sends `device.op` to the active box. Does nothing when there is none.
    fn send_op(&mut self, data: Value, pending: Option<Pending>) {
        if let Some(a) = self.active.clone() {
            self.send_to(&a.client, "device.op", Some(data), pending);
        }
    }

    fn send_clear(&mut self, ch: Ch) {
        if let Some(a) = self.active.clone() {
            self.send_to(&a.client, "device.op.clear", Some(protocol::clear(&a.slot, ch)), None);
        }
    }

    fn slot(&self) -> Option<String> {
        self.active.as_ref().map(|a| a.slot.clone())
    }

    // ---------- clocks ----------

    fn advance(&mut self, now: Instant) {
        let dt = (now.saturating_duration_since(self.last).as_millis() as u64).min(MAX_DT_MS);
        self.last = now;
        if dt == 0 {
            return;
        }
        let ready = self.ready();

        for ch in Ch::BOTH {
            self.override_clock(ch, dt, now);
        }

        for ch in Ch::BOTH {
            let p = &mut self.lists[ch.idx()];
            if !(ready && p.status == PlStatus::Playing && !p.held && !p.items.is_empty()) {
                continue;
            }
            p.queued_ms -= dt as i64;
            p.pos_ms += dt;
            while let Some(dur) = p.cur().map(|i| i.dur as u64 * 1000) {
                if p.pos_ms < dur {
                    break;
                }
                let over = p.pos_ms - dur;
                if !p.advance() {
                    p.restart(); // a "once" playlist has finished
                    self.dirty = true;
                    break;
                }
                p.pos_ms = over;
                self.dirty = true;
            }
        }

        if self.session.status == SessStatus::Running && !(self.any_held() && !self.any_advancing()) {
            self.session.elapsed_ms += dt;
            let len = self.session.length_s as u64 * 1000;
            let all_stopped = self.lists.iter().all(|p| p.items.is_empty() || p.status == PlStatus::Stopped);
            if (len > 0 && self.session.elapsed_ms >= len) || all_stopped {
                self.end_session();
            }
        }
    }

    fn end_session(&mut self) {
        info!("session finished");
        self.session.status = SessStatus::Finished;
        let len = self.session.length_s as u64 * 1000;
        if len > 0 {
            self.session.elapsed_ms = self.session.elapsed_ms.min(len);
        }
        for ch in Ch::BOTH {
            self.cancel_override(ch, false);
            self.halt(ch);
        }
        self.dirty = true;
    }

    // ---------- playlists on the box ----------

    /// Clears the channel's queue and returns the playlist to the start, stopped.
    fn halt(&mut self, ch: Ch) {
        let was_active = self.lists[ch.idx()].status != PlStatus::Stopped && !self.lists[ch.idx()].held;
        if self.ready() && was_active {
            self.send_clear(ch);
        }
        self.lists[ch.idx()].restart();
        self.dirty = true;
    }

    /// After something changed what is playing, drop the queued frames and send them again from the play cursor.
    fn resync(&mut self, ch: Ch) {
        let p = &self.lists[ch.idx()];
        if self.ready() && p.status == PlStatus::Playing && !p.held {
            self.send_clear(ch);
        }
        self.lists[ch.idx()].reset_send();
    }

    /// Keeps about two seconds of frames queued ahead of each playing channel.
    fn top_up(&mut self) {
        let Some(slot) = self.slot() else { return };
        for ch in Ch::BOTH {
            loop {
                let p = &mut self.lists[ch.idx()];
                if p.status != PlStatus::Playing || p.held || p.items.is_empty() || p.send.exhausted || p.queued_ms >= LOOKAHEAD_MS {
                    break;
                }
                let frames = p.take_frames(SEGMENT_FRAMES);
                if frames.is_empty() {
                    break;
                }
                p.queued_ms += frames.len() as i64 * wave::FRAME_MS as i64;
                let data = protocol::pulse(&slot, ch, &frames);
                self.send_op(data, None);
            }
        }
    }

    // ---------- levels ----------

    /// Sends a level step when the goal has changed, and gives up gracefully when the box caps the level.
    ///
    /// One step at a time: after a step, nothing more is sent until the box's reported level has changed (it moved) or
    /// the app has answered and a moment has passed (it did not move, because it is capped), or the app never answered.
    fn steer_levels(&mut self, now: Instant) {
        let Some(slot) = self.slot() else { return };
        for ch in Ch::BOTH {
            let Some(goal) = self.goal(ch) else { continue };
            let c = &mut self.chans[ch.idx()];
            if !c.adopted {
                continue;
            }
            if c.goal_sent != Some(goal) {
                c.goal_sent = Some(goal);
                c.reached = false;
                c.attempts = 0;
                c.limited = false;
            }
            if let Some(sent) = c.inflight {
                let waited = now.saturating_duration_since(sent);
                if c.answered && waited >= AFTER_ANSWER {
                    c.inflight = None; // answered, and the level did not move: the box is holding it
                } else if waited >= STEP_TIMEOUT {
                    // no answer at all: we cannot trust the level we know, so wait for a fresh report
                    warn!("channel {} did not answer a level step", ch.name());
                    c.inflight = None;
                    c.level = None;
                    continue;
                } else {
                    continue;
                }
            }
            if c.reached || c.limited {
                continue;
            }
            let Some(level) = c.level else { continue };
            if level == goal {
                c.reached = true;
                continue;
            }
            if c.attempts >= MAX_ATTEMPTS {
                // the box (or its app) is holding the level below what we asked for: accept it and stop pushing
                warn!("channel {} stays at {} instead of {}; treating that as the box's limit", ch.name(), level, goal);
                c.limited = true;
                self.dirty = true;
                continue;
            }
            c.attempts += 1;
            c.inflight = Some(now);
            c.answered = false;
            let delta = (goal as i32 - level as i32).clamp(-(HARDWARE_MAX as i32), HARDWARE_MAX as i32);
            self.send_op(protocol::add_intensity(&slot, ch, delta), Some(Pending::Step(ch)));
        }
    }

    /// The box reported a level for a channel.
    fn on_level(&mut self, ch: Ch, new: u32, _now: Instant) {
        let max = self.cap(ch);
        let plain_off = {
            let p = &self.lists[ch.idx()];
            match p.cur() {
                Some(it) if p.status == PlStatus::Playing || p.held => it.level as i64,
                _ => 0,
            }
        };
        let overriding = self.ovs[ch.idx()].as_ref().is_some_and(|o| o.phase == OvPhase::Active);
        let c = &mut self.chans[ch.idx()];
        let old = c.level;
        c.level = Some(new);
        if old == Some(new) {
            return; // nothing new: other properties changed, such as the battery
        }
        self.dirty = true;
        if !c.adopted {
            // first report since the box connected: take it as the base level, so connecting never changes the output
            c.base = new.min(max);
            c.adopted = true;
            c.goal_sent = Some(new.min(max));
            c.reached = new <= max;
            return;
        }
        // the level moved, so the box's report has caught up with any step in flight
        let was_inflight = c.inflight.take().is_some();
        if c.reached && !was_inflight && Some(new) != c.goal_sent && !overriding {
            // the wheel on the box, or the app, changed the level: adopt it so the page matches
            c.base = (new as i64 - plain_off).clamp(0, max as i64) as u32;
            c.goal_sent = Some(new);
            info!("channel {} changed on the box to {}; base level is now {}", ch.name(), new, c.base);
        }
    }

    // ---------- overrides ----------

    fn start_run(&mut self, ch: Ch) -> bool {
        let Some(slot) = self.slot() else { return false };
        let plain = self.plain_target(ch);
        let cap = self.cap(ch);
        let Some(o) = self.ovs[ch.idx()].as_mut() else { return false };
        let Some(w) = wave::get(&o.wf) else { return false };
        // never ask for more than the level can take: stay between 0 and the max
        let target = (plain as i64 + o.delta as i64).clamp(0, cap as i64);
        o.applied = (target - plain as i64) as i32;
        o.phase = OvPhase::Active;
        o.elapsed_ms = 0;
        o.next_in_ms = 0;
        let (applied, dur_ms, delta_mode) = (o.applied, o.dur_ms, self.cfg.override_mode);
        let frame_count = (dur_ms / wave::FRAME_MS) as usize;
        let frames: Vec<String> = (0..frame_count).map(|i| w.frame_at(i as u64 * wave::FRAME_MS).to_string()).collect();

        let held_before = self.lists[ch.idx()].held;
        if !held_before {
            // what was queued for the playlist is cleared; the override's frames take its place
            self.send_clear(ch);
        }
        self.lists[ch.idx()].held = true;
        self.lists[ch.idx()].queued_ms = 0;
        if delta_mode == OverrideMode::Temp && applied != 0 {
            self.send_op(protocol::temp_intensity(&slot, ch, applied, dur_ms), None);
        }
        for chunk in frames.chunks(OVERRIDE_CHUNK_FRAMES) {
            self.send_op(protocol::pulse(&slot, ch, chunk), None);
        }
        self.dirty = true;
        true
    }

    fn override_clock(&mut self, ch: Ch, dt: u64, _now: Instant) {
        let i = ch.idx();
        let Some(mut o) = self.ovs[i].take() else { return };
        match o.phase {
            OvPhase::Active => {
                o.elapsed_ms += dt;
                if o.elapsed_ms < o.dur_ms {
                    self.ovs[i] = Some(o);
                    return;
                }
                // the run is over: hand the channel back
                self.lists[i].held = false;
                if self.lists[i].status == PlStatus::Playing {
                    self.lists[i].reset_send();
                }
                self.dirty = true;
                if o.every_ms > 0 && (o.times == 0 || o.run_index < o.times) {
                    o.phase = OvPhase::Waiting;
                    o.next_in_ms = o.every_ms.saturating_sub(o.dur_ms);
                    o.elapsed_ms = 0;
                    self.ovs[i] = Some(o);
                }
            }
            OvPhase::Waiting => {
                if o.next_in_ms > dt {
                    o.next_in_ms -= dt;
                    self.ovs[i] = Some(o);
                } else {
                    o.run_index += 1;
                    self.ovs[i] = Some(o);
                    if !self.start_run(ch) {
                        self.ovs[i] = None;
                    }
                }
            }
        }
    }

    /// Ends a channel's override. With `resume`, the playlist carries on if it was playing.
    fn cancel_override(&mut self, ch: Ch, resume: bool) {
        let i = ch.idx();
        let Some(o) = self.ovs[i].take() else { return };
        if o.phase == OvPhase::Active && self.ready() {
            self.send_clear(ch); // drops the override's frames and the app's temporary change
        }
        self.lists[i].held = false;
        if resume && self.lists[i].status == PlStatus::Playing {
            self.lists[i].reset_send();
        }
        self.dirty = true;
    }

    // ---------- link and device ----------

    fn find_active(&self) -> Option<Active> {
        for c in &self.clients {
            for d in &c.devices {
                if d.kind == protocol::COYOTE_3 && d.slot_state.get("hasDevice").and_then(Value::as_bool) == Some(true) {
                    return Some(Active { client: c.id.clone(), slot: d.slot_id.clone() });
                }
            }
        }
        None
    }

    fn active_device(&self) -> Option<&Device> {
        let a = self.active.as_ref()?;
        self.clients.iter().find(|c| c.id == a.client)?.devices.iter().find(|d| d.slot_id == a.slot)
    }

    fn refresh_device(&mut self, now: Instant) {
        let new_active = self.find_active();
        if new_active != self.active {
            if self.active.is_some() {
                self.on_link_lost();
            }
            if let Some(a) = &new_active {
                info!("box ready: client {} slot {}", a.client, a.slot);
            }
            self.active = new_active;
            self.dirty = true;
        }
        let Some(dev) = self.active_device() else { return };
        let levels: Vec<(Ch, u32)> = [(Ch::A, "intensityA"), (Ch::B, "intensityB")]
            .into_iter()
            .filter_map(|(ch, key)| dev.props.get(key).and_then(Value::as_u64).map(|v| (ch, v.min(HARDWARE_MAX as u64) as u32)))
            .collect();
        for (ch, v) in levels {
            self.on_level(ch, v, now);
        }
        // the app's own limit for a channel can come down (it is set in the app), and the base cannot stay above it
        for ch in Ch::BOTH {
            let cap = self.cap(ch);
            let c = &mut self.chans[ch.idx()];
            if c.base > cap {
                info!("channel {} is limited to {cap} by the app; its base level comes down from {}", ch.name(), c.base);
                c.base = cap;
                self.dirty = true;
            }
        }
    }

    /// The box went away: nothing can be sent, so everything stops where it is.
    fn on_link_lost(&mut self) {
        warn!("box lost; stopping playback");
        for ch in Ch::BOTH {
            self.ovs[ch.idx()] = None;
            self.lists[ch.idx()].held = false;
            self.lists[ch.idx()].restart();
            self.chans[ch.idx()].reset_link();
        }
        if self.session.status != SessStatus::Stopped {
            self.session.status = SessStatus::Stopped;
            self.session.elapsed_ms = 0;
        }
        self.pending.clear();
        self.dirty = true;
    }

    fn net(&mut self, ev: NetEvent, now: Instant) {
        match ev {
            NetEvent::Hello(id) => {
                info!("controller id {id}");
                self.controller_id = Some(id);
                self.dirty = true;
            }
            NetEvent::Closed => {
                self.controller_id = None;
                self.clients.clear();
                self.reset_ping();
                self.refresh_device(now);
                self.dirty = true;
            }
            NetEvent::Attached(id) => {
                info!("app attached: {id}");
                if self.clients.is_empty() {
                    self.reset_ping();
                    self.ping.attached = Some(now);
                }
                self.clients.push(Client { id: id.clone(), devices: Vec::new() });
                self.send_to(&id, "devices.get", None, Some(Pending::Devices));
                self.dirty = true;
            }
            NetEvent::Detached(id) => {
                info!("app detached: {id}");
                self.clients.retain(|c| c.id != id);
                if self.clients.is_empty() {
                    self.reset_ping();
                }
                self.refresh_device(now);
                self.dirty = true;
            }
            NetEvent::Data { client, data } => self.on_data(&client, &data, now),
        }
    }

    fn on_data(&mut self, client: &str, data: &Value, now: Instant) {
        match data.get("t").and_then(Value::as_str) {
            Some("ev") => self.on_event(client, data, now),
            Some("resp") => self.on_response(client, data, now),
            other => debug!("ignoring app message {other:?}"),
        }
    }

    fn on_response(&mut self, client: &str, data: &Value, now: Instant) {
        let Some(id) = data.get("reqId").and_then(Value::as_str) else { return };
        let err = data.get("error").and_then(Value::as_str);
        if let Some(e) = err {
            warn!("the app rejected request {id}: {e}");
        }
        match self.pending.remove(id) {
            Some(Pending::Step(ch)) => {
                let c = &mut self.chans[ch.idx()];
                c.answered = true;
                if err.is_some() {
                    c.inflight = None; // refused: nothing is coming
                }
            }
            Some(Pending::Devices) => {
                if let Some(list) = data.pointer("/result/devices") {
                    self.set_devices(client, list);
                    self.refresh_device(now);
                    self.dirty = true;
                }
            }
            Some(Pending::Ping(sent)) => {
                let ms = now.saturating_duration_since(sent).as_millis().min(u32::MAX as u128) as u32;
                self.ping.req = None;
                self.ping.last_reply = Some(now);
                self.ping.recent.push_back(ms);
                if self.ping.recent.len() > PING_KEEP {
                    self.ping.recent.pop_front();
                }
                self.dirty = true;
            }
            None => {}
        }
    }

    // ---------- the app's health ----------

    fn reset_ping(&mut self) {
        if let Some(id) = self.ping.req.take() {
            self.pending.remove(&id);
        }
        self.ping = PingStats::default();
        self.dirty = true;
    }

    /// Pings the app every few seconds, and notes when it stops answering. A phone that has gone to sleep or lost its
    /// Wi-Fi would otherwise look connected for the half minute it takes the socket to time out.
    fn update_ping(&mut self, now: Instant) {
        let Some(app) = self.clients.first().map(|c| c.id.clone()) else { return };
        if self.ping.sent.is_none_or(|t| now.saturating_duration_since(t) >= PING_EVERY) {
            if let Some(old) = self.ping.req.take() {
                self.pending.remove(&old);
            }
            self.send_to(&app, "ping", None, Some(Pending::Ping(now)));
            self.ping.req = Some(self.next_req.to_string());
            self.ping.sent = Some(now);
        }
        let since = self.ping.last_reply.or(self.ping.attached).unwrap_or(now);
        let silent = now.saturating_duration_since(since);
        let stalled = (silent >= PING_STALL).then_some(silent.as_secs());
        if stalled != self.ping.stalled {
            if stalled.is_some() && self.ping.stalled.is_none() {
                warn!("the app has not answered a ping for {} s", silent.as_secs());
            }
            self.ping.stalled = stalled;
            self.dirty = true;
        }
    }

    fn ping_json(&self) -> Value {
        let r = &self.ping.recent;
        let avg = (!r.is_empty()).then(|| (r.iter().map(|&m| m as u64).sum::<u64>() / r.len() as u64) as u32);
        json!({ "ms": r.back(), "avg": avg, "max": r.iter().max(), "silent": self.ping.stalled })
    }

    // ---------- the app's buttons ----------

    fn press_button(&mut self, n: u64, now: Instant) {
        let action = usize::try_from(n).ok().and_then(|i| self.cfg.buttons.get(i).cloned()).flatten();
        let (text, ok) = match action {
            None => (format!("Phone button {n} pressed, with nothing assigned to it"), false),
            Some(a) if a.needs_box() && !self.ready() => (format!("Phone button {n}: {} (not done: no box is connected)", a.describe()), false),
            Some(a) => {
                let done = self.run_button(&a, now);
                (format!("Phone button {n}: {}{}", a.describe(), if done { "" } else { " (not done)" }), done)
            }
        };
        info!("{text}");
        self.press_seq += 1;
        self.press = Some(Press { seq: self.press_seq, button: n, text, ok });
        self.dirty = true;
    }

    /// Runs the action as the commands the page would send. False if there was nothing for it to do.
    fn run_button(&mut self, action: &ButtonAction, now: Instant) -> bool {
        let sel = |ch: ChSel| match ch {
            ChSel::A => "A",
            ChSel::B => "B",
            ChSel::AB => "AB",
        };
        let cmds: Vec<Value> = match action {
            ButtonAction::Stop => vec![json!({ "cmd": "stopAll", "arg": {} })],
            ButtonAction::Toggle { ch } => {
                let playing = ChSel::channels(Some(*ch)).into_iter().any(|c| self.lists[c.idx()].status == PlStatus::Playing);
                vec![json!({ "cmd": if playing { "pause" } else { "play" }, "arg": { "ch": sel(*ch) } })]
            }
            ButtonAction::Next { ch } => vec![json!({ "cmd": "next", "arg": { "ch": sel(*ch) } })],
            ButtonAction::Prev { ch } => vec![json!({ "cmd": "prev", "arg": { "ch": sel(*ch) } })],
            ButtonAction::CancelOverride { ch } => vec![json!({ "cmd": "cancelOverride", "arg": { "ch": sel(*ch) } })],
            // a channel held by an override keeps its level until the override ends, so it is left out
            ButtonAction::Level { ch, delta } => ChSel::channels(Some(*ch))
                .into_iter()
                .filter(|c| self.ovs[c.idx()].is_none())
                .map(|c| json!({ "cmd": "bump", "arg": { "ch": c.name(), "delta": delta } }))
                .collect(),
            ButtonAction::Override { preset } => match self.library.overrides.iter().find(|o| o.name.eq_ignore_ascii_case(preset)) {
                Some(o) => vec![json!({ "cmd": "override", "arg": { "ch": o.ch, "delta": o.delta, "dur": o.dur, "wf": o.wf, "every": o.every, "times": o.times } })],
                None => Vec::new(),
            },
            ButtonAction::SessionToggle => {
                vec![json!({ "cmd": if self.session.status == SessStatus::Running { "sessionPause" } else { "sessionStart" }, "arg": {} })]
            }
            ButtonAction::SessionStop => vec![json!({ "cmd": "sessionStop", "arg": {} })],
        };
        let any = !cmds.is_empty();
        for c in cmds {
            self.command(c, now);
        }
        any
    }
    fn set_devices(&mut self, client: &str, list: &Value) {
        let Some(arr) = list.as_array() else { return };
        let devices: Vec<Device> = arr.iter().filter_map(parse_device).collect();
        devices.iter().for_each(log_device);
        if let Some(c) = self.clients.iter_mut().find(|c| c.id == client) {
            c.devices = devices;
        }
    }

    fn on_event(&mut self, client: &str, ev: &Value, now: Instant) {
        let Some(name) = ev.get("ev").and_then(Value::as_str) else { return };
        match name {
            "devices.snapshot" => {
                if let Some(list) = ev.get("devices") {
                    self.set_devices(client, list);
                }
            }
            "devices.patch" => {
                if let Some(c) = self.clients.iter_mut().find(|c| c.id == client) {
                    for d in ev.get("added").and_then(Value::as_array).into_iter().flatten().filter_map(parse_device) {
                        log_device(&d);
                        match c.devices.iter_mut().find(|x| x.slot_id == d.slot_id) {
                            Some(existing) => *existing = d,
                            None => c.devices.push(d),
                        }
                    }
                    for gone in ev.get("removed").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                        c.devices.retain(|d| d.slot_id != gone);
                    }
                }
            }
            "slots.patch" => {
                if let Some(c) = self.clients.iter_mut().find(|c| c.id == client) {
                    for s in ev.get("slots").and_then(Value::as_array).into_iter().flatten() {
                        let Some(id) = s.get("slotId").and_then(Value::as_str) else { continue };
                        if let Some(d) = c.devices.iter_mut().find(|d| d.slot_id == id) {
                            if let Some(p) = s.get("props") {
                                if let Some(power) = p.get("power") {
                                    info!("device {id} reports battery {power}");
                                }
                                protocol::deep_merge(&mut d.props, p);
                            }
                            if let Some(p) = s.get("slotState") {
                                protocol::deep_merge(&mut d.slot_state, p);
                            }
                        }
                    }
                }
            }
            "custom.action" => {
                // a button tapped in the app: numbered 0 to 9, with no meaning of its own
                match ev.get("action").and_then(Value::as_u64).filter(|&n| n < crate::buttons::BUTTONS as u64) {
                    Some(n) => self.press_button(n, now),
                    None => warn!("app {client} sent a custom action that is not 0 to 9: {ev}"),
                }
                return;
            }
            _ => return,
        }
        self.refresh_device(now);
        self.dirty = true;
    }

    // ---------- commands ----------

    fn command(&mut self, raw: Value, now: Instant) {
        let cmd: Command = match serde_json::from_value(raw.clone()) {
            Ok(c) => c,
            Err(e) => {
                warn!("ignoring a command that did not parse ({e}): {raw}");
                return;
            }
        };
        debug!("command {cmd:?}");
        match cmd {
            Command::Play { ch } => {
                if self.ready() {
                    for c in ChSel::channels(ch) {
                        self.play(c);
                    }
                }
            }
            Command::Pause { ch } => ChSel::channels(ch).into_iter().for_each(|c| self.pause(c)),
            Command::Halt { ch } => ChSel::channels(ch).into_iter().for_each(|c| self.halt(c)),
            Command::Next { ch } => ChSel::channels(ch).into_iter().for_each(|c| self.next(c)),
            Command::Prev { ch } => ChSel::channels(ch).into_iter().for_each(|c| self.prev(c)),
            Command::Jump { ch, index } => {
                let p = &mut self.lists[ch.idx()];
                if self.active.is_some() && index < p.items.len() {
                    let id = p.items[index].id.clone();
                    p.rebuild(Some(id));
                    p.pos_ms = 0;
                    p.status = PlStatus::Playing;
                    self.resync(ch);
                }
            }
            Command::Mode { ch, mode } => {
                for c in ChSel::channels(ch) {
                    let p = &mut self.lists[c.idx()];
                    let keep = p.cur_id();
                    p.mode = mode;
                    p.rebuild(keep);
                    self.resync(c);
                }
            }
            Command::Add { ch, wf, dur, level } => {
                if wave::get(&wf).is_none() {
                    warn!("unknown waveform {wf}");
                    return;
                }
                let max = self.max() as i32;
                for c in ChSel::channels(ch) {
                    let id = self.new_item_id();
                    let item = Item { id: id.clone(), wf: wf.clone(), dur: dur.clamp(MIN_ITEM_SECS, MAX_ITEM_SECS), level: level.unwrap_or(0).clamp(-max, max) };
                    let p = &mut self.lists[c.idx()];
                    let keep = p.cur_id().or(Some(id));
                    p.items.push(item);
                    p.rebuild(keep);
                    self.resync(c);
                }
            }
            Command::Remove { ch, id } => {
                let p = &mut self.lists[ch.idx()];
                let Some(i) = p.items.iter().position(|x| x.id == id) else { return };
                let was_current = p.index() == i;
                let mut keep = p.cur_id();
                p.items.remove(i);
                if p.items.is_empty() {
                    self.halt(ch);
                    return;
                }
                if was_current {
                    p.pos_ms = 0;
                    keep = Some(p.items[i.min(p.items.len() - 1)].id.clone());
                }
                p.rebuild(keep);
                self.resync(ch);
            }
            Command::Move { ch, id, to } => {
                let p = &mut self.lists[ch.idx()];
                let Some(from) = p.items.iter().position(|x| x.id == id) else { return };
                let keep = p.cur_id();
                let it = p.items.remove(from);
                p.items.insert(to.min(p.items.len()), it);
                p.rebuild(keep);
                self.resync(ch);
            }
            Command::Update { ch, id, dur, level } => {
                let max = self.max() as i32;
                let p = &mut self.lists[ch.idx()];
                let cur = p.index();
                let Some(i) = p.items.iter().position(|x| x.id == id) else { return };
                let mut resync = false;
                if let Some(d) = dur {
                    p.items[i].dur = d.clamp(MIN_ITEM_SECS, MAX_ITEM_SECS);
                    if i == cur {
                        p.pos_ms = p.pos_ms.min((p.items[i].dur as u64 * 1000).saturating_sub(1));
                    }
                    resync = true;
                }
                if let Some(l) = level {
                    p.items[i].level = l.clamp(-max, max);
                }
                if resync {
                    self.resync(ch);
                }
            }
            Command::Clear { ch } => {
                for c in ChSel::channels(ch) {
                    self.lists[c.idx()].items.clear();
                    self.halt(c);
                    self.lists[c.idx()].name = None;
                }
            }
            Command::Save { ch, name } => self.save_playlist(ch, &name),
            Command::Load { ch, name } => self.load_playlist(ch, &name),
            Command::SaveSession { name } => self.save_session(&name),
            Command::LoadSession { name } => self.load_session(&name),
            Command::SaveOverride { name, ch, delta, dur, wf, every, times } => {
                let name = name.trim().chars().take(40).collect::<String>();
                if name.is_empty() {
                    return;
                }
                let max = self.max() as i32;
                let every = every.unwrap_or(0);
                let item = SavedOverride {
                    version: 1,
                    name: name.clone(),
                    ch: ch.map_or("AB", |c| match c {
                        ChSel::A => "A",
                        ChSel::B => "B",
                        ChSel::AB => "AB",
                    })
                    .into(),
                    delta: delta.clamp(-max, max),
                    dur: dur.clamp(1, MAX_OVERRIDE_SECS),
                    wf,
                    every,
                    times: if every > 0 { times.unwrap_or(0) } else { 0 },
                };
                log_err(self.library.overrides.upsert(item), "saving the override preset");
                self.persist_config();
            }
            Command::DeleteSaved { kind, name } => {
                let r = match kind.as_str() {
                    "playlists" => self.library.playlists.remove(&name),
                    "sessions" => self.library.sessions.remove(&name),
                    "overrides" => self.library.overrides.remove(&name),
                    other => {
                        warn!("cannot delete from unknown kind {other}");
                        return;
                    }
                };
                log_err(r.map(|_| ()), "deleting a saved file");
                self.persist_config();
            }
            Command::SessionStart {} => self.session_start(),
            Command::SessionPause {} => self.session_pause(),
            Command::SessionStop {} => self.session_stop(),
            Command::SessionLength { length } => {
                self.session.length_s = length.min(MAX_SESSION_SECS);
                self.ws_dirty = true;
            }
            Command::Override { ch, delta, dur, wf, every, times } => {
                if !self.ready() || wave::get(&wf).is_none() {
                    return;
                }
                let max = self.max() as i32;
                let dur_s = dur.clamp(1, MAX_OVERRIDE_SECS) as u64;
                let every_s = every.filter(|&e| e > 0).map_or(0, |e| (e as u64).clamp(dur_s + 1, 3600));
                for c in ChSel::channels(ch) {
                    self.cancel_override(c, false);
                    self.ovs[c.idx()] = Some(Override {
                        wf: wf.clone(),
                        delta: delta.clamp(-max, max),
                        dur_ms: dur_s * 1000,
                        every_ms: every_s * 1000,
                        times: if every_s > 0 { times.unwrap_or(0).min(99) } else { 0 },
                        run_index: 1,
                        phase: OvPhase::Active,
                        elapsed_ms: 0,
                        next_in_ms: 0,
                        applied: 0,
                    });
                    if !self.start_run(c) {
                        self.ovs[c.idx()] = None;
                    }
                }
            }
            Command::CancelOverride { ch } => ChSel::channels(ch).into_iter().for_each(|c| self.cancel_override(c, true)),
            Command::Intensity { ch, target } => {
                if self.ready() && self.ovs[ch.idx()].is_none() {
                    self.chans[ch.idx()].base = target.min(self.cap(ch));
                }
            }
            Command::Bump { ch, delta } => {
                if self.ready() && self.ovs[ch.idx()].is_none() {
                    let cap = self.cap(ch);
                    let c = &mut self.chans[ch.idx()];
                    c.base = (c.base as i64 + delta as i64).clamp(0, cap as i64) as u32;
                }
            }
            Command::StopAll {} => self.stop_all(),
            Command::SetCeiling { value } => self.set_ceiling(value),
            Command::SetPrefs { theme, lib_dur, ov_form } => {
                if let Some(t) = theme.filter(|t| matches!(t.as_str(), "system" | "light" | "dark")) {
                    self.cfg.prefs.theme = t;
                }
                if let Some(d) = lib_dur {
                    self.cfg.prefs.lib_dur = d.clamp(MIN_ITEM_SECS, MAX_ITEM_SECS);
                }
                if let Some(f) = ov_form {
                    self.cfg.prefs.ov_form = f;
                }
                self.persist_config();
            }
            Command::SetButton { n, action } => {
                if n < self.cfg.buttons.len() {
                    self.cfg.buttons[n] = action.and_then(ButtonAction::normalized);
                    self.persist_config();
                }
            }
            Command::SetLink {} | Command::SetSpeed {} => {}
        }
        self.dirty = true;
        self.ws_dirty = true;
        let _ = now;
    }

    fn play(&mut self, ch: Ch) {
        let p = &mut self.lists[ch.idx()];
        if p.items.is_empty() {
            return;
        }
        p.status = PlStatus::Playing;
        if !p.held {
            p.reset_send();
        }
    }

    fn pause(&mut self, ch: Ch) {
        let p = &mut self.lists[ch.idx()];
        if p.status != PlStatus::Playing {
            return;
        }
        p.status = PlStatus::Paused;
        let held = p.held;
        p.queued_ms = 0;
        if self.ready() && !held {
            self.send_clear(ch);
        }
    }

    fn next(&mut self, ch: Ch) {
        let p = &mut self.lists[ch.idx()];
        if p.items.is_empty() {
            return;
        }
        if !p.advance() {
            self.halt(ch);
            return;
        }
        self.resync(ch);
    }

    fn prev(&mut self, ch: Ch) {
        let p = &mut self.lists[ch.idx()];
        if p.items.is_empty() {
            return;
        }
        if p.pos_ms > 3000 || p.cursor == 0 {
            let wrap = p.pos_ms <= 3000 && p.cursor == 0 && p.mode == Mode::Loop;
            p.pos_ms = 0;
            if wrap {
                p.cursor = p.passes[0].len() - 1;
            }
        } else {
            p.cursor -= 1;
            p.pos_ms = 0;
        }
        self.resync(ch);
    }

    fn stop_all(&mut self) {
        info!("stop all");
        self.session.status = SessStatus::Stopped;
        self.session.elapsed_ms = 0;
        let slot = self.slot();
        for ch in Ch::BOTH {
            self.ovs[ch.idx()] = None;
            self.lists[ch.idx()].held = false;
            self.lists[ch.idx()].restart();
            self.chans[ch.idx()].base = 0;
            if let Some(slot) = &slot {
                self.send_clear(ch);
                self.send_op(protocol::set_zero(slot, ch), Some(Pending::Step(ch)));
                // keep checking that the box really is at 0, but wait for its report before sending any step
                let (last, c) = (self.last, &mut self.chans[ch.idx()]);
                c.goal_sent = Some(0);
                c.reached = false;
                c.attempts = 0;
                c.limited = false;
                c.inflight = Some(last);
                c.answered = false;
            }
        }
    }

    fn set_ceiling(&mut self, value: u32) {
        let v = value.clamp(1, HARDWARE_MAX);
        self.cfg.max_intensity = v;
        self.saved.max_intensity = v; // changed in the page, so this one is meant to be kept
        for ch in Ch::BOTH {
            let c = &mut self.chans[ch.idx()];
            c.base = c.base.min(v);
            for it in &mut self.lists[ch.idx()].items {
                it.level = it.level.clamp(-(v as i32), v as i32);
            }
        }
        info!("max intensity is now {v}");
        self.persist_config();
    }

    // ---------- sessions ----------

    fn session_start(&mut self) {
        if !self.ready() || self.lists.iter().all(|p| p.items.is_empty()) {
            return;
        }
        match self.session.status {
            SessStatus::Stopped | SessStatus::Finished => {
                self.session.elapsed_ms = 0;
                for ch in Ch::BOTH {
                    self.halt(ch);
                    self.play(ch);
                }
            }
            _ => {
                for ch in Ch::BOTH {
                    if self.lists[ch.idx()].status == PlStatus::Paused {
                        self.play(ch);
                    }
                }
            }
        }
        self.session.status = SessStatus::Running;
    }

    fn session_pause(&mut self) {
        if self.session.status != SessStatus::Running {
            return;
        }
        self.session.status = SessStatus::Paused;
        for ch in Ch::BOTH {
            self.pause(ch);
        }
    }

    fn session_stop(&mut self) {
        self.session.status = SessStatus::Stopped;
        self.session.elapsed_ms = 0;
        for ch in Ch::BOTH {
            self.halt(ch);
        }
    }

    // ---------- saved library ----------

    fn entries(&self, ch: Ch) -> Vec<crate::model::SavedEntry> {
        self.lists[ch.idx()].items.iter().map(|i| crate::model::SavedEntry { wf: i.wf.clone(), dur: i.dur, level: i.level }).collect()
    }

    fn fill(&mut self, ch: Ch, mode: Mode, entries: &[crate::model::SavedEntry]) {
        let max = HARDWARE_MAX as i32;
        let items: Vec<Item> = entries
            .iter()
            .filter(|e| wave::get(&e.wf).is_some())
            .map(|e| {
                self.next_item += 1;
                Item { id: format!("i{}", self.next_item), wf: e.wf.clone(), dur: e.dur.clamp(MIN_ITEM_SECS, MAX_ITEM_SECS), level: e.level.clamp(-max, max) }
            })
            .collect();
        let p = &mut self.lists[ch.idx()];
        p.items = items;
        p.mode = mode;
        p.restart();
    }

    fn save_playlist(&mut self, ch: Ch, name: &str) {
        let name: String = name.trim().chars().take(40).collect();
        if name.is_empty() || self.lists[ch.idx()].items.is_empty() {
            return;
        }
        let item = SavedPlaylist { version: 1, name: name.clone(), mode: self.lists[ch.idx()].mode, items: self.entries(ch) };
        log_err(self.library.playlists.upsert(item), "saving the playlist");
        self.lists[ch.idx()].name = Some(name);
        self.persist_config();
    }

    fn load_playlist(&mut self, ch: Ch, name: &str) {
        let Some(s) = self.library.playlists.find(name).cloned() else { return };
        self.halt(ch);
        self.fill(ch, s.mode, &s.items);
        self.lists[ch.idx()].name = Some(s.name); // loading never starts output
    }

    fn save_session(&mut self, name: &str) {
        let name: String = name.trim().chars().take(40).collect();
        if name.is_empty() || self.lists.iter().all(|p| p.items.is_empty()) {
            return;
        }
        let ch = |c: Ch| SavedChannel { mode: self.lists[c.idx()].mode, items: self.entries(c) };
        let item = SavedSession { version: 1, name: name.clone(), length: self.session.length_s, a: ch(Ch::A), b: ch(Ch::B) };
        log_err(self.library.sessions.upsert(item), "saving the session");
        self.session.name = Some(name);
        self.persist_config();
    }

    fn load_session(&mut self, name: &str) {
        let Some(s) = self.library.sessions.find(name).cloned() else { return };
        for ch in Ch::BOTH {
            self.cancel_override(ch, false);
        }
        self.session_stop();
        for (ch, data) in [(Ch::A, &s.a), (Ch::B, &s.b)] {
            self.fill(ch, data.mode, &data.items);
            self.lists[ch.idx()].name = None;
        }
        self.session.length_s = s.length.min(MAX_SESSION_SECS);
        self.session.name = Some(s.name);
    }

    fn persist_config(&mut self) {
        self.saved.prefs = self.cfg.prefs.clone();
        self.saved.buttons = self.cfg.buttons.clone();
        self.saved.library = self.library.index();
        if let Err(e) = self.dir.save_config(&self.saved) {
            warn!("could not write config.json: {e:#}");
        }
    }

    fn workspace(&self) -> Workspace {
        let ch = |c: Ch| crate::store::WsChannel { mode: self.lists[c.idx()].mode, items: self.entries(c), name: self.lists[c.idx()].name.clone() };
        Workspace {
            version: 1,
            a: ch(Ch::A),
            b: ch(Ch::B),
            session: crate::store::WsSession { length: self.session.length_s, name: self.session.name.clone() },
        }
    }

    fn save_workspace_now(&mut self) {
        if let Err(e) = save_workspace(&self.dir, &self.workspace()) {
            warn!("could not write workspace.json: {e:#}");
        }
        self.ws_dirty = false;
    }

    /// Recomputes which saved playlists and the saved session have been edited since they were loaded or saved.
    fn refresh_dirty(&mut self) {
        for ch in Ch::BOTH {
            let (mode, entries) = (self.lists[ch.idx()].mode, self.entries(ch));
            let p = &mut self.lists[ch.idx()];
            match p.name.clone().and_then(|n| self.library.playlists.find(&n).cloned()) {
                Some(s) => p.dirty = s.mode != mode || s.items != entries,
                None => {
                    p.name = None;
                    p.dirty = false;
                }
            }
        }
        let snap = |c: Ch, s: &Engine| SavedChannel { mode: s.lists[c.idx()].mode, items: s.entries(c) };
        let (a, b) = (snap(Ch::A, self), snap(Ch::B, self));
        match self.session.name.clone().and_then(|n| self.library.sessions.find(&n).cloned()) {
            Some(s) => self.session.dirty = s.length != self.session.length_s || s.a != a || s.b != b,
            None => {
                self.session.name = None;
                self.session.dirty = false;
            }
        }
    }

    // ---------- after every message ----------

    fn after(&mut self, now: Instant) {
        self.update_ping(now);
        if self.dirty || self.ws_dirty {
            self.refresh_dirty();
        }
        self.steer_levels(now);
        self.top_up();
        if self.ws_dirty && now.saturating_duration_since(self.last_ws_save) >= Duration::from_millis(500) {
            self.save_workspace_now();
            self.last_ws_save = now;
        }
        if self.dirty {
            self.dirty = false;
            self.emit_state();
            self.last_tick_emit = now;
        } else if self.busy() && now.saturating_duration_since(self.last_tick_emit) >= Duration::from_millis(250) {
            self.emit_tick();
            self.last_tick_emit = now;
        }
    }

    // ---------- what the page sees ----------

    fn playlist_json(&self, ch: Ch) -> Value {
        let p = &self.lists[ch.idx()];
        json!({
            "name": p.name, "dirty": p.dirty, "held": p.held, "mode": p.mode,
            "status": p.status, "index": p.index(), "cursor": p.cursor,
            "order": p.passes.first().cloned().unwrap_or_default(),
            "nextOrder": if p.mode == Mode::Once { Vec::new() } else { p.passes.get(1).cloned().unwrap_or_default() },
            "pos": p.pos_ms as f64 / 1000.0,
            "items": p.items,
        })
    }

    fn override_json(&self, ch: Ch) -> Value {
        match &self.ovs[ch.idx()] {
            None => Value::Null,
            Some(o) => json!({
                "wf": o.wf, "delta": o.delta, "dur": o.dur_ms / 1000,
                "every": o.every_ms / 1000, "times": o.times, "runIndex": o.run_index,
                "phase": if o.phase == OvPhase::Active { "active" } else { "waiting" },
                "elapsed": o.elapsed_ms as f64 / 1000.0, "nextIn": o.next_in_ms as f64 / 1000.0,
            }),
        }
    }

    fn saved_json(&self) -> Value {
        let entries = |v: &[crate::model::SavedEntry]| json!(v);
        json!({
            "playlists": self.library.playlists.iter().map(|p| json!({ "name": p.name, "mode": p.mode, "items": entries(&p.items) })).collect::<Vec<_>>(),
            "sessions": self.library.sessions.iter().map(|s| json!({
                "name": s.name, "length": s.length,
                "A": { "mode": s.a.mode, "items": entries(&s.a.items) },
                "B": { "mode": s.b.mode, "items": entries(&s.b.items) },
            })).collect::<Vec<_>>(),
            "overrides": self.library.overrides.iter().map(|o| json!({
                "name": o.name, "ch": o.ch, "delta": o.delta, "dur": o.dur, "wf": o.wf, "every": o.every, "times": o.times,
            })).collect::<Vec<_>>(),
        })
    }

    pub fn state_json(&self) -> Value {
        let dev = self.active_device();
        let chan = |ch: Ch| {
            let c = &self.chans[ch.idx()];
            json!({
                "cap": self.cap(ch),
                "limit": self.limit_json(ch),
                "base": c.base, "level": c.level.unwrap_or(0), "target": self.goal(ch).unwrap_or_else(|| c.level.unwrap_or(0)),
                "circuit": dev.and_then(|d| d.props.get(if ch == Ch::A { "channelAStatus" } else { "channelBStatus" })).and_then(Value::as_u64),
            })
        };
        let device = json!({
            "name": dev.map_or("Coyote 3.0", |d| d.name.as_str()),
            "slotId": self.active.as_ref().map_or("", |a| a.slot.as_str()),
            // the app sends 0 for a battery it has not read, along with zeros for the version and label
            "battery": dev.and_then(|d| d.props.get("power")).filter(|p| p.as_u64() != Some(0)).cloned().unwrap_or(Value::Null),
        });
        let tid = self.controller_id.clone().unwrap_or_default();
        let url = if tid.is_empty() { String::new() } else { format!("{}?tid={}", self.pairing.ws_base, tid) };
        json!({
            "t": "state",
            "state": {
                "link": self.link(),
                "clockRate": 1,
                "pairing": { "url": url, "qr": format!("/api/qr.svg?tid={tid}"), "controllerId": tid, "iface": self.pairing.iface, "ip": self.pairing.ip },
                "app": { "clientId": self.clients.first().map_or("", |c| c.id.as_str()), "ping": self.ping_json() },
                "buttons": self.cfg.buttons,
                "phone": { "press": self.press.as_ref().map(|p| json!({ "seq": p.seq, "button": p.button, "text": p.text, "ok": p.ok })) },
                "device": device,
                "limits": { "ceiling": self.max(), "hardware": HARDWARE_MAX },
                "prefs": self.cfg.prefs,
                "channels": { "A": chan(Ch::A), "B": chan(Ch::B) },
                "saved": self.saved_json(),
                "session": self.session_json(),
                "playlists": { "A": self.playlist_json(Ch::A), "B": self.playlist_json(Ch::B) },
                "overrides": { "A": self.override_json(Ch::A), "B": self.override_json(Ch::B) },
                "config": { "dir": self.dir_display(), "library": self.library.index() },
            }
        })
    }

    /// What the app says about a channel's limits and state, or null if it has not said.
    fn limit_json(&self, ch: Ch) -> Value {
        let key = if ch == Ch::A { "channelA" } else { "channelB" };
        let Some(c) = self.active_device().and_then(|d| d.slot_state.get(key)).filter(|c| c.as_object().is_some_and(|o| !o.is_empty())) else { return Value::Null };
        json!({
            "cap": self.device_cap(ch),
            "absolute": c.pointer("/comfortLimit/absoluteMax"),
            "comfort": c.pointer("/comfortLimit/comfortMax"),
            "muted": c.get("isMuted").and_then(Value::as_bool).unwrap_or(false),
            "overheat": c.pointer("/comfortLimit/overheat").and_then(Value::as_bool).unwrap_or(false),
            "overheatPercent": c.pointer("/comfortLimit/overheatPercent"),
            "warmUp": c.get("warmUpScale"),
        })
    }

    fn session_json(&self) -> Value {
        json!({
            "name": self.session.name, "dirty": self.session.dirty, "length": self.session.length_s,
            "status": self.session.status.name(), "elapsed": self.session.elapsed_ms as f64 / 1000.0,
        })
    }

    fn dir_display(&self) -> String {
        let p = self.dir.path.to_string_lossy().to_string();
        match std::env::var("HOME") {
            Ok(h) if p.starts_with(&h) => format!("~{}", &p[h.len()..]),
            _ => p,
        }
    }

    pub fn tick_json(&self) -> Value {
        let pl = |ch: Ch| {
            let p = &self.lists[ch.idx()];
            json!({
                "index": p.index(), "cursor": p.cursor, "order": p.passes.first().cloned().unwrap_or_default(),
                "nextOrder": if p.mode == Mode::Once { Vec::new() } else { p.passes.get(1).cloned().unwrap_or_default() },
                "pos": p.pos_ms as f64 / 1000.0, "status": p.status,
            })
        };
        json!({
            "t": "tick", "clockRate": 1,
            "session": { "status": self.session.status.name(), "elapsed": self.session.elapsed_ms as f64 / 1000.0 },
            "playlists": { "A": pl(Ch::A), "B": pl(Ch::B) },
            "overrides": { "A": self.override_json(Ch::A), "B": self.override_json(Ch::B) },
        })
    }

    fn emit_state(&mut self) {
        let text: Arc<str> = Arc::from(self.state_json().to_string());
        self.latest.send_replace(Arc::clone(&text));
        let _ = self.events.send(text);
    }

    fn emit_tick(&mut self) {
        let _ = self.events.send(Arc::from(self.tick_json().to_string()));
    }

    /// Total length of a channel's playlist, for tests and diagnostics.
    pub fn playlist_total_ms(&self, ch: Ch) -> u64 {
        self.lists[ch.idx()].total_ms()
    }
}

fn log_err(r: anyhow::Result<()>, what: &str) {
    if let Err(e) = r {
        warn!("problem {what}: {e:#}");
    }
}

/// Records what the app says about a device, in full: the properties differ between devices and app versions.
fn log_device(d: &Device) {
    info!("device {} ({}, {}): props {} slotState {}", d.slot_id, d.name, d.kind, d.props, d.slot_state);
}

fn parse_device(v: &Value) -> Option<Device> {
    let o: &Map<String, Value> = v.as_object()?;
    Some(Device {
        slot_id: o.get("slotId")?.as_str()?.to_string(),
        name: o.get("name").and_then(Value::as_str).unwrap_or("Coyote").to_string(),
        kind: o.get("type").and_then(Value::as_str).unwrap_or("").to_string(),
        props: o.get("props").cloned().unwrap_or_else(|| json!({})),
        slot_state: o.get("slotState").cloned().unwrap_or_else(|| json!({})),
    })
}

/// Runs the engine until it is told to shut down.
pub fn spawn(mut engine: Engine, mut rx: mpsc::UnboundedReceiver<EngineMsg>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                msg = rx.recv() => match msg {
                    Some(EngineMsg::Shutdown) | None => break,
                    Some(m) => engine.handle(m, Instant::now()),
                },
                _ = tick.tick() => engine.tick(Instant::now()),
            }
        }
        engine.shutdown();
    })
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
