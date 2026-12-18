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
    collections::{HashMap, HashSet, VecDeque},
    ops::{Index, IndexMut},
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
    hold::{self, Hold, HoldKind, Side, Step},
    model::*,
    protocol,
    remote::Route,
    store::{Library, SavedBox, SavedChannel, SavedOverride, SavedPlaylist, SavedSession, Workspace, save_workspace},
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
/// The app answered a level step but the box's reported level has not changed: wait this long for a late report before
/// judging it. A step is relative (there is no "set level N"), so the next one is never sent from a level the box has not
/// yet reported: the box may already have applied the first, and a second would add to it (set 50, get 100), and only the
/// box's own limit of 200 would stop that, not our max intensity. If nothing moves in this time the box is taken to be
/// holding the level (capped), and nothing more is sent.
const AFTER_ANSWER: Duration = Duration::from_millis(4000);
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
    /// What came of switching remote access on or off (see `remote.rs`).
    Remote(RemoteStatus),
    Shutdown,
}

/// Where remote access reaches the console from, as `remote.rs` last found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteStatus {
    /// The address the app can be given, or None when there is none.
    pub route: Option<Route>,
    /// Why there is none, when it was asked for.
    pub note: Option<String>,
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
    // `bx` names a box by its key (`box-1`); left out it is the first box, and "all" is every box where that makes sense
    Play { ch: Option<ChSel>, #[serde(rename = "box")] bx: Option<String> },
    Pause { ch: Option<ChSel>, #[serde(rename = "box")] bx: Option<String> },
    Halt { ch: Option<ChSel>, #[serde(rename = "box")] bx: Option<String> },
    Next { ch: Option<ChSel>, #[serde(rename = "box")] bx: Option<String> },
    Prev { ch: Option<ChSel>, #[serde(rename = "box")] bx: Option<String> },
    Jump { ch: Ch, index: usize, #[serde(rename = "box")] bx: Option<String> },
    Mode { ch: Option<ChSel>, mode: Mode, #[serde(rename = "box")] bx: Option<String> },
    Add { ch: Option<ChSel>, wf: String, dur: u32, level: Option<i32>, #[serde(rename = "box")] bx: Option<String> },
    Remove { ch: Ch, id: String, #[serde(rename = "box")] bx: Option<String> },
    Move { ch: Ch, id: String, to: usize, #[serde(rename = "box")] bx: Option<String> },
    Update { ch: Ch, id: String, dur: Option<u32>, level: Option<i32>, #[serde(rename = "box")] bx: Option<String> },
    Clear { ch: Option<ChSel>, #[serde(rename = "box")] bx: Option<String> },
    Save { ch: Ch, name: String, #[serde(rename = "box")] bx: Option<String> },
    Load { ch: Ch, name: String, #[serde(rename = "box")] bx: Option<String> },
    SaveSession { name: String },
    LoadSession { name: String },
    SaveOverride { name: String, ch: Option<ChSel>, delta: i32, dur: u32, wf: String, every: Option<u32>, times: Option<u32> },
    DeleteSaved { kind: String, name: String },
    SessionStart {},
    SessionPause {},
    SessionStop {},
    SessionLength { length: u32 },
    /// Empties every playlist on every box, ends the session, cancels overrides and forgets which session was loaded. Levels and the
    /// session length are left as they are.
    ClearSession {},
    Override { ch: Option<ChSel>, delta: i32, dur: u32, wf: String, every: Option<u32>, times: Option<u32>, #[serde(rename = "box")] bx: Option<String> },
    CancelOverride { ch: Option<ChSel>, #[serde(rename = "box")] bx: Option<String> },
    Intensity { ch: Ch, target: u32, #[serde(rename = "box")] bx: Option<String> },
    Bump { ch: Ch, delta: i32, #[serde(rename = "box")] bx: Option<String> },
    StopAll {},
    /// Backoff, Defer or Cooldown, on both channels of a box ("all" for every box).
    HoldPress { kind: HoldKind, #[serde(rename = "box")] bx: Option<String> },
    /// Ends early whatever can be ended now, on every box.
    HoldEnd {},
    SetHolds { dir: Option<Side>, amount: Option<u32>, dur: Option<u32>, cool: Option<u32> },
    SetCeiling { value: u32 },
    /// Remote access over Tailscale on or off. Saved, and applies at once.
    SetRemote { on: bool },
    /// Stops one box: its playlists and overrides, and its levels to 0. The others carry on.
    StopBox { #[serde(rename = "box")] bx: String },
    RenameBox { #[serde(rename = "box")] bx: String, name: String },
    /// Removes a box that is not connected, with its playlists. A connected box cannot be removed: it would only come back.
    ForgetBox { #[serde(rename = "box")] bx: String },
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
    /// Goes up each time an item in progress ends, is skipped or starts over, which is what releases a hold.
    turn: u64,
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
            turn: 0,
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
        self.end_item();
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

    /// The item in progress, if there is one, is over.
    fn end_item(&mut self) {
        if self.status != PlStatus::Stopped {
            self.turn += 1;
        }
    }

    /// Moves to the next item. False when a "once" playlist has played everything.
    fn advance(&mut self) -> bool {
        self.pos_ms = 0;
        if self.cursor + 1 < self.passes[0].len() {
            self.cursor += 1;
            self.end_item();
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
        self.end_item();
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
    /// Backoff, Defer or Cooldown in effect.
    hold: Option<Hold>,
    /// A Backoff has run its time: the item that is playing stays at base until it ends.
    at_base: bool,
    /// The playlist's `turn` when the above was last brought up to date.
    turn_seen: u64,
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
    Step(Lane),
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

/// Something the page should tell the person once: what happened to a command that could not be done.
struct Notice {
    seq: u64,
    text: String,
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

/// The kinds of box this program drives. They differ in the pulse frames they take (docs/RESEARCH.md, section 6.15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Coyote3,
    Coyote2,
}

impl Kind {
    fn from_type(t: &str) -> Option<Kind> {
        match t {
            protocol::COYOTE_3 => Some(Kind::Coyote3),
            protocol::COYOTE_2 => Some(Kind::Coyote2),
            _ => None,
        }
    }

    fn type_name(self) -> &'static str {
        match self {
            Kind::Coyote3 => protocol::COYOTE_3,
            Kind::Coyote2 => protocol::COYOTE_2,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Kind::Coyote3 => "Coyote 3.0",
            Kind::Coyote2 => "Coyote 2.0",
        }
    }
}

/// One box, as far as the engine is concerned. The first box exists from the start, holding the saved playlists, and
/// takes the first box that connects; others are added as more connect. Boxes are never removed during a run, so an
/// index into `Engine::boxes` stays valid.
struct BoxInfo {
    /// Stable name for commands and saved files: `box-1`, `box-2`, ...
    key: String,
    name: String,
    kind: Kind,
    /// Where the box is reached now, or None while it is not connected.
    active: Option<Active>,
    /// The slot IDs the app has given this box, newest last. Empty until the box first connects.
    ids: Vec<String>,
}

/// One channel of one box: an index into `Engine::boxes`, and which of its two channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Lane {
    b: usize,
    ch: Ch,
}

/// A value kept for every channel of every box.
struct Lanes<T>(Vec<[T; 2]>);

impl<T> Lanes<T> {
    fn iter(&self) -> impl Iterator<Item = &T> {
        self.0.iter().flatten()
    }
}

impl<T> Index<Lane> for Lanes<T> {
    type Output = T;
    fn index(&self, l: Lane) -> &T {
        &self.0[l.b][l.ch.idx()]
    }
}

impl<T> IndexMut<Lane> for Lanes<T> {
    fn index_mut(&mut self, l: Lane) -> &mut T {
        &mut self.0[l.b][l.ch.idx()]
    }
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
    /// The switch `remote.rs` follows. Set when this run can offer remote access (not with `--relay-url`).
    remote_link: Option<watch::Sender<bool>>,
    remote: RemoteStatus,

    controller_id: Option<String>,
    clients: Vec<Client>,
    boxes: Vec<BoxInfo>,
    pending: HashMap<String, Pending>,
    next_req: u64,
    next_item: u64,

    chans: Lanes<Chan>,
    lists: Lanes<Playlist>,
    ovs: Lanes<Option<Override>>,
    session: Session,

    ping: PingStats,
    press: Option<Press>,
    press_seq: u64,
    /// A message for the page to show once, such as why a session was not loaded.
    notice: Option<Notice>,
    notice_seq: u64,
    /// What the app has sent that this program does not use, so each kind is written to the log once, in full.
    seen: HashSet<String>,
    /// The number the next new box takes. Never goes down, so a forgotten box's key is never reused.
    next_box_no: u32,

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
            remote_link: None,
            remote: RemoteStatus::default(),
            controller_id: None,
            clients: Vec::new(),
            boxes: vec![BoxInfo { key: "box-1".into(), name: "Box 1".into(), kind: Kind::Coyote3, active: None, ids: Vec::new() }],
            pending: HashMap::new(),
            next_req: 0,
            next_item: 0,
            chans: Lanes(vec![[Chan::default(), Chan::default()]]),
            lists: Lanes(vec![[Playlist::new(), Playlist::new()]]),
            ovs: Lanes(vec![[None, None]]),
            session: Session { name: None, dirty: false, length_s: workspace.session.length, status: SessStatus::Stopped, elapsed_ms: 0 },
            ping: PingStats::default(),
            press: None,
            press_seq: 0,
            notice: None,
            notice_seq: 0,
            seen: HashSet::new(),
            next_box_no: 1,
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
            let l = Lane { b: 0, ch };
            e.fill(l, w.mode, &w.items);
            e.lists[l].name = w.name.clone();
        }
        // boxes known from earlier runs: the first is the box that already holds the top-level playlists
        for (i, wb) in workspace.boxes.iter().enumerate() {
            let kind = Kind::from_type(&wb.kind).unwrap_or(Kind::Coyote3);
            let b = if i == 0 { 0 } else { e.add_box(kind) };
            let bx = &mut e.boxes[b];
            bx.kind = kind;
            bx.ids = wb.ids.clone();
            if !wb.key.is_empty() {
                bx.key = wb.key.clone();
            }
            if !wb.name.trim().is_empty() {
                bx.name = wb.name.clone();
            }
            if i > 0 {
                for (ch, w) in [(Ch::A, &wb.a), (Ch::B, &wb.b)] {
                    let l = Lane { b, ch };
                    e.fill(l, w.mode, &w.items);
                    e.lists[l].name = w.name.clone();
                }
            }
        }
        // a key is never used twice, even for a box forgotten since: carry on from the highest number seen
        let highest = workspace.boxes.iter().filter_map(|b| b.key.strip_prefix("box-").and_then(|n| n.parse::<u32>().ok())).max().unwrap_or(1);
        e.next_box_no = e.next_box_no.max(workspace.next_box).max(highest);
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
            EngineMsg::Remote(s) => self.on_remote(s),
            EngineMsg::Shutdown => {}
        }
        self.after(now);
    }

    pub fn tick(&mut self, now: Instant) {
        self.advance(now);
        self.after(now);
    }

    /// Offers remote access: from now on the switch is followed, and the pairing code gives the remote address while there is one.
    /// The switch is brought into step with the saved setting.
    pub fn set_remote_link(&mut self, want: watch::Sender<bool>) {
        want.send_replace(self.cfg.remote);
        self.remote_link = Some(want);
        self.dirty = true;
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
    fn device_cap(&self, l: Lane) -> Option<u32> {
        let key = if l.ch == Ch::A { "channelA" } else { "channelB" };
        let v = self.active_device(l.b)?.slot_state.get(key)?.get("intensityMax")?.as_u64()?;
        (v > 0).then(|| v.min(HARDWARE_MAX as u64) as u32)
    }

    /// The most a channel is ever asked for: the server's max intensity, or the app's own limit if that is lower.
    fn cap(&self, l: Lane) -> u32 {
        self.max().min(self.device_cap(l).unwrap_or(u32::MAX))
    }

    /// Box `b` is connected.
    fn ready(&self, b: usize) -> bool {
        self.boxes[b].active.is_some()
    }

    fn any_ready(&self) -> bool {
        self.boxes.iter().any(|x| x.active.is_some())
    }

    /// Every channel of every box.
    fn lanes(&self) -> Vec<Lane> {
        (0..self.boxes.len()).flat_map(|b| Ch::BOTH.map(|ch| Lane { b, ch })).collect()
    }

    /// The boxes a command names: left out, the first box; "all", every box.
    fn boxes_for(&self, bx: &Option<String>) -> Vec<usize> {
        match bx.as_deref() {
            None => vec![0],
            Some("all") => (0..self.boxes.len()).collect(),
            Some(k) => match self.boxes.iter().position(|b| b.key == k) {
                Some(i) => vec![i],
                None => {
                    warn!("ignoring a command for unknown box {k}");
                    Vec::new()
                }
            },
        }
    }

    fn lanes_for(&self, bx: &Option<String>, ch: Option<ChSel>) -> Vec<Lane> {
        self.boxes_for(bx).into_iter().flat_map(|b| ChSel::channels(ch).into_iter().map(move |ch| Lane { b, ch })).collect()
    }

    fn lane_for(&self, bx: &Option<String>, ch: Ch) -> Option<Lane> {
        self.boxes_for(bx).first().map(|&b| Lane { b, ch })
    }

    fn lane_name(&self, l: Lane) -> String {
        if self.boxes.len() > 1 { format!("{} channel {}", self.boxes[l.b].name, l.ch.name()) } else { format!("channel {}", l.ch.name()) }
    }

    fn link(&self) -> &'static str {
        if self.controller_id.is_none() || self.clients.is_empty() {
            "waiting"
        } else if !self.any_ready() {
            "attached"
        } else {
            "ready"
        }
    }

    fn clamp_level(&self, l: Lane, v: i64) -> u32 {
        v.clamp(0, self.cap(l) as i64) as u32
    }

    /// The level of the item that is playing, relative to base. 0 when nothing is playing, and while the item is being
    /// kept at base after a Backoff.
    fn item_offset(&self, l: Lane) -> i64 {
        let p = &self.lists[l];
        match p.cur() {
            Some(it) if !self.chans[l].at_base && (p.status == PlStatus::Playing || p.held) => it.level as i64,
            _ => 0,
        }
    }

    /// The base level plus the level of the item that is playing.
    fn item_target(&self, l: Lane) -> u32 {
        self.clamp_level(l, self.chans[l].base as i64 + self.item_offset(l))
    }

    /// The level a hold keeps a channel at, before it starts to climb back.
    fn held_level(&self, l: Lane, h: &Hold) -> u32 {
        let base = self.chans[l].base;
        match h.kind {
            HoldKind::Backoff => 0,
            HoldKind::Defer => self.defer_from(l, h.reference(base)),
            HoldKind::Cooldown => h.level.min(base).min(self.cap(l)),
        }
    }

    /// Where a Defer that offsets from `reference` puts a channel.
    fn defer_from(&self, l: Lane, reference: u32) -> u32 {
        let v = self.cfg.holds.defer_level(reference);
        let v = if self.lists[l].status == PlStatus::Paused { v.min(self.chans[l].base) } else { v };
        v.min(self.cap(l))
    }

    /// The level the channel is actually at, leaving out anything an override is adding: the lower of what it is being
    /// steered to and what the box reports, so a box holding the level down counts as where it is.
    fn level_now(&self, l: Lane) -> u32 {
        let asked = self.plain_target(l);
        self.chans[l].level.map_or(asked, |v| v.min(asked))
    }

    /// The level a Defer pressed now would offset from. Pressing it again while it holds starts its time again from the
    /// same level, rather than stepping further each press; on the way back it can not start from higher than before.
    fn defer_reference(&self, l: Lane) -> u32 {
        let c = &self.chans[l];
        match c.hold {
            Some(h) if h.kind == HoldKind::Defer && !h.ramping => h.reference(c.base),
            Some(h) if h.kind == HoldKind::Defer => self.level_now(l).min(h.reference(c.base)),
            _ => self.level_now(l),
        }
    }

    /// What the channel outputs with no override: the item's level, or what a hold makes of it.
    fn plain_target(&self, l: Lane) -> u32 {
        match &self.chans[l].hold {
            Some(h) if h.ramping => hold::climb(h.from, self.item_target(l), h.elapsed_ms).min(self.cap(l)),
            Some(h) => self.held_level(l, h),
            None => self.item_target(l),
        }
    }

    /// The level the controller steers the box toward. None while the app's own temporary change is in effect.
    fn goal(&self, l: Lane) -> Option<u32> {
        match &self.ovs[l] {
            Some(o) if o.phase == OvPhase::Active => match self.cfg.override_mode {
                OverrideMode::Temp => None,
                OverrideMode::Step => Some(self.clamp_level(l, self.plain_target(l) as i64 + o.applied as i64)),
            },
            _ => Some(self.plain_target(l)),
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
            || self.lanes().into_iter().any(|l| self.chans[l].hold.is_some())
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

    /// Sends `device.op` to box `b`. Does nothing when it is not connected.
    fn send_op(&mut self, b: usize, data: Value, pending: Option<Pending>) {
        if let Some(a) = self.boxes[b].active.clone() {
            self.send_to(&a.client, "device.op", Some(data), pending);
        }
    }

    fn send_clear(&mut self, l: Lane) {
        if let Some(a) = self.boxes[l.b].active.clone() {
            self.send_to(&a.client, "device.op.clear", Some(protocol::clear(&a.slot, l.ch)), None);
        }
    }

    fn slot(&self, b: usize) -> Option<String> {
        self.boxes[b].active.as_ref().map(|a| a.slot.clone())
    }

    /// A `device.op` that plays `frames` on a channel, in the frame format that box takes.
    fn pulse_op(&self, l: Lane, slot: &str, frames: &[String]) -> Value {
        match self.boxes[l.b].kind {
            Kind::Coyote3 => protocol::pulse(slot, l.ch, frames),
            Kind::Coyote2 => protocol::pulse_v2(slot, l.ch, frames),
        }
    }

    // ---------- clocks ----------

    fn advance(&mut self, now: Instant) {
        let dt = (now.saturating_duration_since(self.last).as_millis() as u64).min(MAX_DT_MS);
        self.last = now;
        if dt == 0 {
            return;
        }

        for l in self.lanes() {
            self.override_clock(l, dt, now);
        }

        for l in self.lanes() {
            let ready = self.ready(l.b);
            let p = &mut self.lists[l];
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

        self.update_holds(dt);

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
        for l in self.lanes() {
            self.cancel_override(l, false);
            self.hold_stop(l);
            self.halt(l);
        }
        self.dirty = true;
    }

    // ---------- Backoff, Defer and Cooldown ----------

    /// Releases what an ended item releases, and moves the holds on by `dt`.
    fn update_holds(&mut self, dt: u64) {
        for l in self.lanes() {
            let turn = self.lists[l].turn;
            let c = &mut self.chans[l];
            if c.turn_seen != turn {
                c.turn_seen = turn;
                self.dirty |= std::mem::take(&mut c.at_base);
                match &mut c.hold {
                    Some(h) if h.free => {}
                    Some(h) if h.kind == HoldKind::Backoff => h.item_over = true,
                    Some(_) => {
                        c.hold = None;
                        self.dirty = true;
                    }
                    None => {}
                }
            }
            let Some(mut h) = self.chans[l].hold else { continue };
            match h.advance(dt, &self.cfg.holds) {
                Step::Stay => self.chans[l].hold = Some(h),
                Step::Climb => {
                    h.climb_from(self.held_level(l, &h));
                    self.chans[l].hold = Some(h);
                    self.dirty = true;
                }
                Step::Release { at_base } => {
                    self.release(l, at_base);
                }
            }
        }
    }

    fn release(&mut self, l: Lane, at_base: bool) {
        let playing = self.lists[l].status != PlStatus::Stopped;
        let c = &mut self.chans[l];
        c.hold = None;
        c.at_base = at_base && playing;
        self.dirty = true;
    }

    /// Both channels of the named boxes are held, except where a button of higher precedence is already in effect.
    fn press_hold(&mut self, kind: HoldKind, bx: &Option<String>) {
        for l in self.lanes_for(bx, None) {
            if !self.ready(l.b) || self.chans[l].hold.is_some_and(|h| h.kind > kind) {
                continue;
            }
            // an override would keep raising the channel
            self.cancel_override(l, true);
            let level = if kind == HoldKind::Defer { self.defer_reference(l) } else { self.level_now(l) };
            let turn = self.lists[l].turn;
            let c = &mut self.chans[l];
            c.hold = Some(Hold::new(kind, level, c.base));
            c.at_base = false;
            c.turn_seen = turn;
            info!("{}: {}", self.lane_name(l), kind.label());
            // Backoff is off at once: 0 is the one level that can be set outright, whatever the box last reported
            if kind == HoldKind::Backoff {
                self.send_zero(l);
            }
            self.dirty = true;
        }
    }

    /// A Defer or Cooldown starts its climb back. A Backoff goes straight to base, once it has been off long enough.
    fn end_holds(&mut self) {
        for l in self.lanes() {
            let Some(mut h) = self.chans[l].hold else { continue };
            if !h.can_end() {
                continue;
            }
            info!("{}: {} ended early", self.lane_name(l), h.kind.label());
            if h.kind == HoldKind::Backoff {
                self.release(l, true);
            } else {
                h.climb_from(self.held_level(l, &h));
                self.chans[l].hold = Some(h);
                self.dirty = true;
            }
        }
    }

    /// Stop ends everything but a Backoff, which keeps counting with no item left to cut it short.
    fn hold_stop(&mut self, l: Lane) {
        let c = &mut self.chans[l];
        c.at_base = false;
        match &mut c.hold {
            Some(h) if h.kind == HoldKind::Backoff => {
                h.free = true;
                h.item_over = false;
            }
            _ => c.hold = None,
        }
        self.dirty = true;
    }

    /// True, and the page is told, if a hold forbids raising this channel.
    fn refuse_raise(&mut self, l: Lane) -> bool {
        let Some(h) = self.chans[l].hold else { return false };
        let name = self.lane_name(l);
        let name = name.strip_prefix("channel").map_or_else(|| name.clone(), |rest| format!("Channel{rest}"));
        self.tell(format!("{name} is held by {}, so nothing can raise it yet.", h.kind.label()));
        true
    }

    // ---------- playlists on the box ----------

    /// Clears the channel's queue and returns the playlist to the start, stopped.
    fn halt(&mut self, l: Lane) {
        let was_active = self.lists[l].status != PlStatus::Stopped && !self.lists[l].held;
        if self.ready(l.b) && was_active {
            self.send_clear(l);
        }
        self.lists[l].restart();
        self.dirty = true;
    }

    /// After something changed what is playing, drop the queued frames and send them again from the play cursor.
    fn resync(&mut self, l: Lane) {
        let p = &self.lists[l];
        if self.ready(l.b) && p.status == PlStatus::Playing && !p.held {
            self.send_clear(l);
        }
        self.lists[l].reset_send();
    }

    /// Keeps about two seconds of frames queued ahead of each playing channel.
    fn top_up(&mut self) {
        for l in self.lanes() {
            let Some(slot) = self.slot(l.b) else { continue };
            loop {
                let p = &mut self.lists[l];
                if p.status != PlStatus::Playing || p.held || p.items.is_empty() || p.send.exhausted || p.queued_ms >= LOOKAHEAD_MS {
                    break;
                }
                let frames = p.take_frames(SEGMENT_FRAMES);
                if frames.is_empty() {
                    break;
                }
                p.queued_ms += frames.len() as i64 * wave::FRAME_MS as i64;
                let data = self.pulse_op(l, &slot, &frames);
                self.send_op(l.b, data, None);
            }
        }
    }

    // ---------- levels ----------

    /// Sends a level step when the goal has changed, and gives up gracefully when the box caps the level.
    ///
    /// One step at a time: after a step, nothing more is sent until the box's reported level has changed (it moved) or
    /// the app has answered and a moment has passed (it did not move, because it is capped), or the app never answered.
    fn steer_levels(&mut self, now: Instant) {
        for l in self.lanes() {
            let Some(slot) = self.slot(l.b) else { continue };
            let Some(goal) = self.goal(l) else { continue };
            let name = self.lane_name(l);
            let c = &mut self.chans[l];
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
                    // answered, and the level did not move for a long while: the box is holding it. Do not step again
                    // from the level we know, which may only be stale, since the first step may already have landed.
                    c.inflight = None;
                    if !c.reached && !c.limited && c.level.is_some_and(|l| Some(l) != c.goal_sent) {
                        warn!("{name} stays at {} instead of {goal}; treating that as the box's limit", c.level.unwrap_or(0));
                        c.limited = true;
                        self.dirty = true;
                    }
                    continue;
                } else if !c.answered && waited >= STEP_TIMEOUT {
                    // no answer at all: we cannot trust the level we know, so wait for a fresh report
                    warn!("{name} did not answer a level step");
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
                warn!("{name} stays at {level} instead of {goal}; treating that as the box's limit");
                c.limited = true;
                self.dirty = true;
                continue;
            }
            c.attempts += 1;
            c.inflight = Some(now);
            c.answered = false;
            let delta = (goal as i32 - level as i32).clamp(-(HARDWARE_MAX as i32), HARDWARE_MAX as i32);
            self.send_op(l.b, protocol::add_intensity(&slot, l.ch, delta), Some(Pending::Step(l)));
        }
    }

    /// The box reported a level for a channel.
    fn on_level(&mut self, l: Lane, new: u32, _now: Instant) {
        let max = self.cap(l);
        let name = self.lane_name(l);
        let plain_off = self.item_offset(l);
        let overriding = self.ovs[l].as_ref().is_some_and(|o| o.phase == OvPhase::Active);
        let c = &mut self.chans[l];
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
            let sent = c.goal_sent.unwrap_or(new);
            match &mut c.hold {
                Some(h) if new < sent => {
                    // turned down while held: the base comes down with it, and what the hold works from, so it is not
                    // raised back
                    let by = sent - new;
                    h.level = if h.kind == HoldKind::Defer { h.reference(c.base).saturating_sub(by) } else { h.level.min(new) };
                    c.base = c.base.saturating_sub(by);
                    h.base = c.base;
                    h.from = h.from.min(new);
                    c.goal_sent = Some(new);
                    info!("{name} turned down on the box to {new}; base level is now {}", c.base);
                }
                Some(h) => {
                    // nothing raises a held channel, so it is steered back
                    info!("{name} turned up on the box to {new} while held by {}; bringing it back", h.kind.label());
                    c.goal_sent = None;
                }
                None => {
                    c.base = (new as i64 - plain_off).clamp(0, max as i64) as u32;
                    c.goal_sent = Some(new);
                    info!("{name} changed on the box to {new}; base level is now {}", c.base);
                }
            }
        }
    }

    // ---------- overrides ----------

    fn start_run(&mut self, l: Lane) -> bool {
        let Some(slot) = self.slot(l.b) else { return false };
        let plain = self.plain_target(l);
        let cap = self.cap(l);
        let Some(o) = self.ovs[l].as_mut() else { return false };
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

        let held_before = self.lists[l].held;
        if !held_before {
            // what was queued for the playlist is cleared; the override's frames take its place
            self.send_clear(l);
        }
        self.lists[l].held = true;
        self.lists[l].queued_ms = 0;
        if delta_mode == OverrideMode::Temp && applied != 0 {
            self.send_op(l.b, protocol::temp_intensity(&slot, l.ch, applied, dur_ms), None);
        }
        for chunk in frames.chunks(OVERRIDE_CHUNK_FRAMES) {
            let data = self.pulse_op(l, &slot, chunk);
            self.send_op(l.b, data, None);
        }
        self.dirty = true;
        true
    }

    fn override_clock(&mut self, l: Lane, dt: u64, _now: Instant) {
        let Some(mut o) = self.ovs[l].take() else { return };
        match o.phase {
            OvPhase::Active => {
                o.elapsed_ms += dt;
                if o.elapsed_ms < o.dur_ms {
                    self.ovs[l] = Some(o);
                    return;
                }
                // the run is over: hand the channel back
                self.lists[l].held = false;
                if self.lists[l].status == PlStatus::Playing {
                    self.lists[l].reset_send();
                }
                self.dirty = true;
                if o.every_ms > 0 && (o.times == 0 || o.run_index < o.times) {
                    o.phase = OvPhase::Waiting;
                    o.next_in_ms = o.every_ms.saturating_sub(o.dur_ms);
                    o.elapsed_ms = 0;
                    self.ovs[l] = Some(o);
                }
            }
            OvPhase::Waiting => {
                if o.next_in_ms > dt {
                    o.next_in_ms -= dt;
                    self.ovs[l] = Some(o);
                } else {
                    o.run_index += 1;
                    self.ovs[l] = Some(o);
                    if !self.start_run(l) {
                        self.ovs[l] = None;
                    }
                }
            }
        }
    }

    /// Ends a channel's override. With `resume`, the playlist carries on if it was playing.
    fn cancel_override(&mut self, l: Lane, resume: bool) {
        let Some(o) = self.ovs[l].take() else { return };
        if o.phase == OvPhase::Active && self.ready(l.b) {
            self.send_clear(l); // drops the override's frames and the app's temporary change
        }
        self.lists[l].held = false;
        if resume && self.lists[l].status == PlStatus::Playing {
            self.lists[l].reset_send();
        }
        self.dirty = true;
    }

    // ---------- link and device ----------

    /// Every box the apps expose that this program can drive and that is connected to its app over Bluetooth.
    fn found_devices(&self) -> Vec<(Active, Kind)> {
        let mut out = Vec::new();
        for c in &self.clients {
            for d in &c.devices {
                let Some(kind) = Kind::from_type(&d.kind) else { continue };
                if d.slot_state.get("hasDevice").and_then(Value::as_bool) == Some(true) {
                    out.push((Active { client: c.id.clone(), slot: d.slot_id.clone() }, kind));
                }
            }
        }
        out
    }

    fn active_device(&self, b: usize) -> Option<&Device> {
        let a = self.boxes[b].active.as_ref()?;
        self.clients.iter().find(|c| c.id == a.client)?.devices.iter().find(|d| d.slot_id == a.slot)
    }

    /// Adds a box that has never been seen before.
    fn add_box(&mut self, kind: Kind) -> usize {
        self.next_box_no += 1;
        let n = self.next_box_no;
        self.boxes.push(BoxInfo { key: format!("box-{n}"), name: format!("Box {n}"), kind, active: None, ids: Vec::new() });
        self.chans.0.push([Chan::default(), Chan::default()]);
        self.lists.0.push([Playlist::new(), Playlist::new()]);
        self.ovs.0.push([None, None]);
        self.boxes.len() - 1
    }

    /// Which box a device belongs to: the one the app has given this ID before, the first box if it has never connected
    /// (it holds the saved playlists), the only known box if it is of this kind and not connected (the app has most
    /// likely given it a new ID), and otherwise a new box.
    fn box_for(&mut self, a: &Active, kind: Kind) -> usize {
        let free = |x: &BoxInfo| x.active.is_none();
        let i = if let Some(i) = self.boxes.iter().position(|x| x.ids.contains(&a.slot) && free(x)) {
            i
        } else if let Some(i) = self.boxes.iter().position(|x| x.ids.is_empty() && free(x)) {
            i
        } else if self.boxes.len() == 1 && free(&self.boxes[0]) && self.boxes[0].kind == kind {
            0
        } else {
            self.add_box(kind)
        };
        let bx = &mut self.boxes[i];
        bx.kind = kind;
        if !bx.ids.contains(&a.slot) {
            bx.ids.push(a.slot.clone());
        }
        i
    }

    fn refresh_device(&mut self, now: Instant) {
        let found = self.found_devices();
        // boxes that are no longer there
        for b in 0..self.boxes.len() {
            let Some(a) = self.boxes[b].active.clone() else { continue };
            if !found.iter().any(|(f, _)| *f == a) {
                self.on_link_lost(b);
                self.boxes[b].active = None;
                self.dirty = true;
            }
        }
        // boxes that have appeared
        for (a, kind) in found {
            if self.boxes.iter().any(|x| x.active.as_ref() == Some(&a)) {
                continue;
            }
            let b = self.box_for(&a, kind);
            info!("{} ready: client {} slot {}", self.boxes[b].name, a.client, a.slot);
            self.boxes[b].active = Some(a);
            self.dirty = true;
            self.ws_dirty = true; // the box, and the ID the app gave it, are remembered
        }
        for b in 0..self.boxes.len() {
            let Some(dev) = self.active_device(b) else { continue };
            let levels: Vec<(Ch, u32)> = [(Ch::A, "intensityA"), (Ch::B, "intensityB")]
                .into_iter()
                .filter_map(|(ch, key)| dev.props.get(key).and_then(Value::as_u64).map(|v| (ch, v.min(HARDWARE_MAX as u64) as u32)))
                .collect();
            for (ch, v) in levels {
                self.on_level(Lane { b, ch }, v, now);
            }
            // the app's own limit for a channel can come down (it is set in the app), and the base cannot stay above it
            for ch in Ch::BOTH {
                let l = Lane { b, ch };
                let cap = self.cap(l);
                let name = self.lane_name(l);
                let c = &mut self.chans[l];
                if c.base > cap {
                    info!("{name} is limited to {cap} by the app; its base level comes down from {}", c.base);
                    c.base = cap;
                    self.dirty = true;
                }
            }
        }
    }

    /// A box went away: nothing can be sent to it, so its playback stops where it is. The others carry on.
    fn on_link_lost(&mut self, b: usize) {
        warn!("{} lost; stopping its playback", self.boxes[b].name);
        for ch in Ch::BOTH {
            let l = Lane { b, ch };
            self.ovs[l] = None;
            self.lists[l].held = false;
            self.hold_stop(l);
            self.lists[l].restart();
            self.chans[l].reset_link();
        }
        let others = (0..self.boxes.len()).any(|i| i != b && self.ready(i));
        if !others && self.session.status != SessStatus::Stopped {
            self.session.status = SessStatus::Stopped;
            self.session.elapsed_ms = 0;
        }
        self.pending.retain(|_, p| !matches!(p, Pending::Step(l) if l.b == b));
        self.dirty = true;
    }

    /// `remote.rs` says whether it is listening on the Tailscale address now.
    fn on_remote(&mut self, s: RemoteStatus) {
        if self.remote_link.is_none() {
            return;
        }
        if self.cfg.remote
            && let Some(note) = &s.note
            && self.remote.note != s.note
        {
            self.tell(format!("Remote access is on but not working. {note}"));
        }
        self.remote = s;
        self.dirty = true;
    }

    /// What the app is told to connect to: the remote address while remote access is on and there is one, else the Wi-Fi one.
    /// Returns the address without the pairing id, the interface and address to show, and which of the two it is.
    fn pairing_route(&self) -> (String, String, String, &'static str) {
        match (&self.remote_link, self.cfg.remote, &self.remote.route) {
            (Some(_), true, Some(r)) => (r.ws_base.clone(), String::new(), r.host.clone(), "tailscale"),
            _ => (self.pairing.ws_base.clone(), self.pairing.iface.clone(), self.pairing.ip.clone(), "wifi"),
        }
    }

    fn remote_json(&self) -> Value {
        let supported = self.remote_link.is_some();
        let on = supported && self.cfg.remote;
        let route = self.remote.route.as_ref().filter(|_| on);
        json!({
            "supported": supported, "on": on, "active": route.is_some(),
            "host": route.map(|r| r.host.as_str()), "page": route.map(|r| r.page.as_str()),
            "note": self.remote.note.as_ref().filter(|_| on),
        })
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
            other => self.note_unknown("a message of kind", &format!("{other:?}"), data),
        }
    }

    fn on_response(&mut self, client: &str, data: &Value, now: Instant) {
        let Some(id) = data.get("reqId").and_then(Value::as_str) else { return };
        let err = data.get("error").and_then(Value::as_str);
        if let Some(e) = err {
            warn!("the app rejected request {id}: {e}");
        }
        match self.pending.remove(id) {
            Some(Pending::Step(l)) => {
                let c = &mut self.chans[l];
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
            Some(a) if a.needs_box() && !self.any_ready() => (format!("Phone button {n}: {} (not done: no box is connected)", a.describe()), false),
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
                let playing = ChSel::channels(Some(*ch)).into_iter().any(|c| self.lists[Lane { b: 0, ch: c }].status == PlStatus::Playing);
                vec![json!({ "cmd": if playing { "pause" } else { "play" }, "arg": { "ch": sel(*ch) } })]
            }
            ButtonAction::Next { ch } => vec![json!({ "cmd": "next", "arg": { "ch": sel(*ch) } })],
            ButtonAction::Prev { ch } => vec![json!({ "cmd": "prev", "arg": { "ch": sel(*ch) } })],
            ButtonAction::CancelOverride { ch } => vec![json!({ "cmd": "cancelOverride", "arg": { "ch": sel(*ch) } })],
            // a channel held by an override keeps its level until the override ends, so it is left out, as is one that
            // Backoff, Defer or Cooldown holds when the button would raise it
            ButtonAction::Level { ch, delta } => ChSel::channels(Some(*ch))
                .into_iter()
                .filter(|c| self.ovs[Lane { b: 0, ch: *c }].is_none() && !(*delta > 0 && self.chans[Lane { b: 0, ch: *c }].hold.is_some()))
                .map(|c| json!({ "cmd": "bump", "arg": { "ch": c.name(), "delta": delta } }))
                .collect(),
            ButtonAction::Override { preset } => match self.library.overrides.iter().find(|o| {
                let held = |c| self.chans[Lane { b: 0, ch: c }].hold.is_some();
                let all_held = if o.ch == "A" { held(Ch::A) } else if o.ch == "B" { held(Ch::B) } else { held(Ch::A) && held(Ch::B) };
                o.name.eq_ignore_ascii_case(preset) && !all_held
            }) {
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

    /// Writes something the app sent that nothing here uses, the first time each kind is seen: a device or an event this program
    /// does not know shows up in the log instead of vanishing.
    fn note_unknown(&mut self, kind: &str, what: &str, payload: &Value) {
        if self.seen.insert(format!("{kind}:{what}")) {
            let text = payload.to_string();
            let text: String = text.chars().take(800).collect();
            info!("the app sent {kind} {what:?}, which this program does not use: {text}");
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
                let mut unknown_slots: Vec<(String, Value)> = Vec::new();
                if let Some(c) = self.clients.iter_mut().find(|c| c.id == client) {
                    for s in ev.get("slots").and_then(Value::as_array).into_iter().flatten() {
                        let Some(id) = s.get("slotId").and_then(Value::as_str) else { continue };
                        if !c.devices.iter().any(|d| d.slot_id == id) {
                            unknown_slots.push((id.to_string(), s.clone()));
                        }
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
                for (id, patch) in unknown_slots {
                    self.note_unknown("an update for the device", &id, &patch);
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
            other => {
                self.note_unknown("an event", other, ev);
                return;
            }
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
            Command::Play { ch, bx } => {
                for l in self.lanes_for(&bx, ch) {
                    if self.ready(l.b) {
                        self.play(l);
                    }
                }
            }
            Command::Pause { ch, bx } => self.lanes_for(&bx, ch).into_iter().for_each(|l| self.pause(l)),
            Command::Halt { ch, bx } => {
                for l in self.lanes_for(&bx, ch) {
                    self.hold_stop(l);
                    self.halt(l);
                }
            }
            Command::Next { ch, bx } => self.lanes_for(&bx, ch).into_iter().for_each(|l| self.next(l)),
            Command::Prev { ch, bx } => self.lanes_for(&bx, ch).into_iter().for_each(|l| self.prev(l)),
            Command::Jump { ch, index, bx } => {
                let Some(l) = self.lane_for(&bx, ch) else { return };
                let ready = self.ready(l.b);
                let p = &mut self.lists[l];
                if ready && index < p.items.len() {
                    let id = p.items[index].id.clone();
                    p.end_item();
                    p.rebuild(Some(id));
                    p.pos_ms = 0;
                    p.status = PlStatus::Playing;
                    self.resync(l);
                }
            }
            Command::Mode { ch, mode, bx } => {
                for l in self.lanes_for(&bx, ch) {
                    let p = &mut self.lists[l];
                    let keep = p.cur_id();
                    p.mode = mode;
                    p.rebuild(keep);
                    self.resync(l);
                }
            }
            Command::Add { ch, wf, dur, level, bx } => {
                if wave::get(&wf).is_none() {
                    warn!("unknown waveform {wf}");
                    return;
                }
                let max = self.max() as i32;
                for l in self.lanes_for(&bx, ch) {
                    let id = self.new_item_id();
                    let item = Item { id: id.clone(), wf: wf.clone(), dur: dur.clamp(MIN_ITEM_SECS, MAX_ITEM_SECS), level: level.unwrap_or(0).clamp(-max, max) };
                    let p = &mut self.lists[l];
                    let keep = p.cur_id().or(Some(id));
                    p.items.push(item);
                    p.rebuild(keep);
                    self.resync(l);
                }
            }
            Command::Remove { ch, id, bx } => {
                let Some(l) = self.lane_for(&bx, ch) else { return };
                let p = &mut self.lists[l];
                let Some(i) = p.items.iter().position(|x| x.id == id) else { return };
                let was_current = p.index() == i;
                let mut keep = p.cur_id();
                p.items.remove(i);
                if p.items.is_empty() {
                    self.halt(l);
                    return;
                }
                if was_current {
                    p.end_item();
                    p.pos_ms = 0;
                    keep = Some(p.items[i.min(p.items.len() - 1)].id.clone());
                }
                p.rebuild(keep);
                self.resync(l);
            }
            Command::Move { ch, id, to, bx } => {
                let Some(l) = self.lane_for(&bx, ch) else { return };
                let p = &mut self.lists[l];
                let Some(from) = p.items.iter().position(|x| x.id == id) else { return };
                let keep = p.cur_id();
                let it = p.items.remove(from);
                p.items.insert(to.min(p.items.len()), it);
                p.rebuild(keep);
                self.resync(l);
            }
            Command::Update { ch, id, dur, level, bx } => {
                let Some(l) = self.lane_for(&bx, ch) else { return };
                let max = self.max() as i32;
                let p = &mut self.lists[l];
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
                    self.resync(l);
                }
            }
            Command::Clear { ch, bx } => {
                for l in self.lanes_for(&bx, ch) {
                    self.lists[l].items.clear();
                    self.halt(l);
                    self.lists[l].name = None;
                }
            }
            Command::Save { ch, name, bx } => {
                if let Some(l) = self.lane_for(&bx, ch) {
                    self.save_playlist(l, &name);
                }
            }
            Command::Load { ch, name, bx } => {
                if let Some(l) = self.lane_for(&bx, ch) {
                    self.load_playlist(l, &name);
                }
            }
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
            Command::ClearSession {} => self.clear_session(),
            Command::SessionLength { length } => {
                self.session.length_s = length.min(MAX_SESSION_SECS);
                self.ws_dirty = true;
            }
            Command::Override { ch, delta, dur, wf, every, times, bx } => {
                if wave::get(&wf).is_none() {
                    return;
                }
                let max = self.max() as i32;
                let dur_s = dur.clamp(1, MAX_OVERRIDE_SECS) as u64;
                let every_s = every.filter(|&e| e > 0).map_or(0, |e| (e as u64).clamp(dur_s + 1, 3600));
                for l in self.lanes_for(&bx, ch) {
                    if !self.ready(l.b) || self.refuse_raise(l) {
                        continue;
                    }
                    self.cancel_override(l, false);
                    self.ovs[l] = Some(Override {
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
                    if !self.start_run(l) {
                        self.ovs[l] = None;
                    }
                }
            }
            Command::CancelOverride { ch, bx } => self.lanes_for(&bx, ch).into_iter().for_each(|l| self.cancel_override(l, true)),
            Command::Intensity { ch, target, bx } => {
                if let Some(l) = self.lane_for(&bx, ch)
                    && self.ready(l.b)
                    && self.ovs[l].is_none()
                    && !(target > self.chans[l].base && self.refuse_raise(l))
                {
                    self.chans[l].base = target.min(self.cap(l));
                }
            }
            Command::Bump { ch, delta, bx } => {
                if let Some(l) = self.lane_for(&bx, ch)
                    && self.ready(l.b)
                    && self.ovs[l].is_none()
                    && !(delta > 0 && self.refuse_raise(l))
                {
                    let cap = self.cap(l);
                    let c = &mut self.chans[l];
                    c.base = (c.base as i64 + delta as i64).clamp(0, cap as i64) as u32;
                }
            }
            Command::StopAll {} => self.stop_all(),
            Command::HoldPress { kind, bx } => self.press_hold(kind, &bx),
            Command::HoldEnd {} => self.end_holds(),
            Command::SetHolds { dir, amount, dur, cool } => {
                let h = &mut self.cfg.holds;
                h.dir = dir.unwrap_or(h.dir);
                h.amount = amount.unwrap_or(h.amount);
                h.dur = dur.unwrap_or(h.dur);
                h.cool = cool.unwrap_or(h.cool);
                h.sanitize();
                self.persist_config();
            }
            Command::StopBox { bx } => {
                if let Some(i) = self.boxes.iter().position(|b| b.key == bx) {
                    self.stop_box(i);
                } else {
                    warn!("ignoring a stop for unknown box {bx}");
                }
            }
            Command::ForgetBox { bx } => match self.boxes.iter().position(|b| b.key == bx) {
                Some(i) => self.forget_box(i),
                None => warn!("ignoring a forget of unknown box {bx}"),
            },
            Command::RenameBox { bx, name } => {
                let name: String = name.trim().chars().take(24).collect();
                match self.boxes.iter_mut().find(|b| b.key == bx) {
                    Some(b) if !name.is_empty() => {
                        b.name = name;
                        self.ws_dirty = true;
                    }
                    _ => warn!("ignoring a rename of {bx}"),
                }
            }
            Command::SetCeiling { value } => self.set_ceiling(value),
            Command::SetRemote { on } => {
                if self.remote_link.is_none() {
                    self.tell("Remote access is not offered in this run (it is not available when --relay-url is used).".into());
                } else {
                    self.cfg.remote = on;
                    if !on {
                        self.remote = RemoteStatus::default();
                    }
                    info!("remote access {}", if on { "switched on" } else { "switched off" });
                    self.persist_config();
                    if let Some(l) = &self.remote_link {
                        l.send_replace(on);
                    }
                }
            }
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

    fn play(&mut self, l: Lane) {
        let p = &mut self.lists[l];
        if p.items.is_empty() {
            return;
        }
        p.status = PlStatus::Playing;
        if !p.held {
            p.reset_send();
        }
    }

    fn pause(&mut self, l: Lane) {
        let p = &mut self.lists[l];
        if p.status != PlStatus::Playing {
            return;
        }
        p.status = PlStatus::Paused;
        let held = p.held;
        p.queued_ms = 0;
        if self.ready(l.b) && !held {
            self.send_clear(l);
        }
    }

    fn next(&mut self, l: Lane) {
        let p = &mut self.lists[l];
        if p.items.is_empty() {
            return;
        }
        if !p.advance() {
            self.halt(l);
            return;
        }
        self.resync(l);
    }

    fn prev(&mut self, l: Lane) {
        let p = &mut self.lists[l];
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
        p.end_item();
        self.resync(l);
    }

    /// Tells the page something, once.
    fn tell(&mut self, text: String) {
        info!("{text}");
        self.notice_seq += 1;
        self.notice = Some(Notice { seq: self.notice_seq, text });
        self.dirty = true;
    }

    /// Removes a box that is not connected, with its playlists. The boxes after it move up, so what refers to a box by its
    /// place (a level step waiting for an answer) is adjusted. The last box is not removed but made new: the program always has
    /// one, ready to take the next box that connects.
    fn forget_box(&mut self, b: usize) {
        let name = self.boxes[b].name.clone();
        if self.boxes[b].active.is_some() {
            self.tell(format!("{name} is connected, so it cannot be removed: it would only come back. Disconnect it in the DG-LAB app first."));
            return;
        }
        self.boxes.remove(b);
        self.chans.0.remove(b);
        self.lists.0.remove(b);
        self.ovs.0.remove(b);
        self.pending.retain(|_, p| !matches!(p, Pending::Step(l) if l.b == b));
        for p in self.pending.values_mut() {
            if let Pending::Step(l) = p
                && l.b > b
            {
                l.b -= 1;
            }
        }
        if self.boxes.is_empty() {
            self.add_box(Kind::Coyote3);
        }
        info!("{name} forgotten");
        self.ws_dirty = true;
        self.dirty = true;
    }

    fn stop_all(&mut self) {
        info!("stop all");
        self.session.status = SessStatus::Stopped;
        self.session.elapsed_ms = 0;
        for l in self.lanes() {
            self.stop_lane(l);
        }
    }

    /// Stops one box. The session carries on if another box is still playing, and ends by itself if none is.
    fn stop_box(&mut self, b: usize) {
        info!("stop {}", self.boxes[b].name);
        for ch in Ch::BOTH {
            self.stop_lane(Lane { b, ch });
        }
    }

    /// Clears a channel's queue, cancels its override, and sets its level to 0.
    fn stop_lane(&mut self, l: Lane) {
        self.ovs[l] = None;
        self.lists[l].held = false;
        self.hold_stop(l);
        self.lists[l].restart();
        self.chans[l].base = 0;
        if self.slot(l.b).is_some() {
            self.send_clear(l);
            self.send_zero(l);
        }
    }

    /// Sets a channel to 0 outright, without waiting for steps in flight.
    fn send_zero(&mut self, l: Lane) {
        if let Some(slot) = self.slot(l.b) {
            self.send_op(l.b, protocol::set_zero(&slot, l.ch), Some(Pending::Step(l)));
            // keep checking that the box really is at 0, but wait for its report before sending any step
            let (last, c) = (self.last, &mut self.chans[l]);
            c.goal_sent = Some(0);
            c.reached = false;
            c.attempts = 0;
            c.limited = false;
            c.inflight = Some(last);
            c.answered = false;
        }
    }

    fn set_ceiling(&mut self, value: u32) {
        let v = value.clamp(1, HARDWARE_MAX);
        self.cfg.max_intensity = v;
        self.saved.max_intensity = v; // changed in the page, so this one is meant to be kept
        for l in self.lanes() {
            let c = &mut self.chans[l];
            c.base = c.base.min(v);
            for it in &mut self.lists[l].items {
                it.level = it.level.clamp(-(v as i32), v as i32);
            }
        }
        info!("max intensity is now {v}");
        self.persist_config();
    }

    // ---------- sessions ----------

    fn session_start(&mut self) {
        if !self.any_ready() || self.lists.iter().all(|p| p.items.is_empty()) {
            return;
        }
        match self.session.status {
            SessStatus::Stopped | SessStatus::Finished => {
                self.session.elapsed_ms = 0;
                for l in self.lanes() {
                    self.halt(l);
                    if self.ready(l.b) {
                        self.play(l);
                    }
                }
            }
            _ => {
                for l in self.lanes() {
                    if self.lists[l].status == PlStatus::Paused {
                        self.play(l);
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
        for l in self.lanes() {
            self.pause(l);
        }
    }

    /// Starts again with nothing loaded: playback stops (and each box's queue is cleared), every playlist is emptied, overrides are
    /// cancelled, and the session is no longer "the saved session X". Saved files are not touched, and neither are base levels,
    /// which belong to the boxes, or the session length.
    fn clear_session(&mut self) {
        for l in self.lanes() {
            self.cancel_override(l, false);
        }
        self.session_stop();
        for l in self.lanes() {
            self.lists[l].items.clear();
            self.halt(l);
            self.lists[l].name = None;
        }
        self.session.name = None;
        self.session.dirty = false;
    }

    fn session_stop(&mut self) {
        self.session.status = SessStatus::Stopped;
        self.session.elapsed_ms = 0;
        for l in self.lanes() {
            self.hold_stop(l);
            self.halt(l);
        }
    }

    // ---------- saved library ----------

    fn entries(&self, l: Lane) -> Vec<crate::model::SavedEntry> {
        self.lists[l].items.iter().map(|i| crate::model::SavedEntry { wf: i.wf.clone(), dur: i.dur, level: i.level }).collect()
    }

    fn fill(&mut self, l: Lane, mode: Mode, entries: &[crate::model::SavedEntry]) {
        let max = HARDWARE_MAX as i32;
        let items: Vec<Item> = entries
            .iter()
            .filter(|e| wave::get(&e.wf).is_some())
            .map(|e| {
                self.next_item += 1;
                Item { id: format!("i{}", self.next_item), wf: e.wf.clone(), dur: e.dur.clamp(MIN_ITEM_SECS, MAX_ITEM_SECS), level: e.level.clamp(-max, max) }
            })
            .collect();
        let p = &mut self.lists[l];
        p.items = items;
        p.mode = mode;
        p.restart();
    }

    fn save_playlist(&mut self, l: Lane, name: &str) {
        let name: String = name.trim().chars().take(40).collect();
        if name.is_empty() || self.lists[l].items.is_empty() {
            return;
        }
        let item = SavedPlaylist { version: 1, name: name.clone(), mode: self.lists[l].mode, items: self.entries(l) };
        log_err(self.library.playlists.upsert(item), "saving the playlist");
        self.lists[l].name = Some(name);
        self.persist_config();
    }

    fn load_playlist(&mut self, l: Lane, name: &str) {
        let Some(s) = self.library.playlists.find(name).cloned() else { return };
        self.halt(l);
        self.fill(l, s.mode, &s.items);
        self.lists[l].name = Some(s.name); // loading never starts output
    }

    /// A box's two channels as a session holds them: the playlist, and the base level if the box is connected.
    fn session_channel(&self, l: Lane) -> SavedChannel {
        SavedChannel { mode: self.lists[l].mode, items: self.entries(l), base: self.ready(l.b).then_some(self.chans[l].base) }
    }

    /// The whole of what a session holds, from what is set now.
    fn session_snapshot(&self, name: &str) -> SavedSession {
        let ch = |b: usize, ch: Ch| self.session_channel(Lane { b, ch });
        SavedSession {
            version: 1,
            name: name.into(),
            length: self.session.length_s,
            box_key: Some(self.boxes[0].key.clone()),
            a: ch(0, Ch::A),
            b: ch(0, Ch::B),
            boxes: (1..self.boxes.len()).map(|b| SavedBox { key: self.boxes[b].key.clone(), name: self.boxes[b].name.clone(), a: ch(b, Ch::A), b: ch(b, Ch::B) }).collect(),
            holds: Some(self.cfg.holds),
        }
    }

    /// The boxes a saved session holds: key, name, and the two channels. The session's own `A` and `B` belong to the box named
    /// by `box_key`, or, in a session saved before that was recorded, to the first box.
    fn session_entries<'a>(&self, s: &'a SavedSession) -> Vec<(String, String, &'a SavedChannel, &'a SavedChannel)> {
        let key = s.box_key.clone().unwrap_or_else(|| self.boxes[0].key.clone());
        let name = self.boxes.iter().find(|b| b.key == key).map_or_else(|| key.clone(), |b| b.name.clone());
        let mut v = vec![(key, name, &s.a, &s.b)];
        v.extend(s.boxes.iter().map(|b| (b.key.clone(), b.name.clone(), &b.a, &b.b)));
        v
    }

    fn save_session(&mut self, name: &str) {
        let name: String = name.trim().chars().take(40).collect();
        if name.is_empty() || self.lists.iter().all(|p| p.items.is_empty()) {
            return;
        }
        let item = self.session_snapshot(&name);
        log_err(self.library.sessions.upsert(item), "saving the session");
        self.session.name = Some(name);
        self.persist_config();
    }

    /// Sets one box's playlists, and its base levels if it is connected and the session has them. A level is held to the
    /// channel's cap. Nothing is started: loading a session never plays anything.
    fn apply_saved_box(&mut self, b: usize, a: &SavedChannel, bch: &SavedChannel) {
        for (ch, data) in [(Ch::A, a), (Ch::B, bch)] {
            let l = Lane { b, ch };
            self.fill(l, data.mode, &data.items);
            self.lists[l].name = None;
            if let Some(base) = data.base
                && self.ready(b)
            {
                let cap = self.cap(l);
                self.chans[l].base = base.min(cap);
                info!("{}: base level {} from the session", self.lane_name(l), self.chans[l].base);
            }
        }
    }

    fn load_session(&mut self, name: &str) {
        let Some(s) = self.library.sessions.find(name).cloned() else { return };
        let entries = self.session_entries(&s);
        // the boxes the session actually uses, which are the ones with something to play
        let used: Vec<&(String, String, &SavedChannel, &SavedChannel)> = entries.iter().filter(|e| !e.2.items.is_empty() || !e.3.items.is_empty()).collect();
        let known = |key: &str| self.boxes.iter().any(|b| b.key == key);
        let up = |key: &str| self.boxes.iter().any(|b| b.key == key && b.active.is_some());
        let gone: Vec<String> = used.iter().filter(|e| !known(&e.0)).map(|e| e.1.clone()).collect();
        let off: Vec<String> = if used.len() >= 2 { used.iter().filter(|e| known(&e.0) && !up(&e.0)).map(|e| e.1.clone()).collect() } else { Vec::new() };
        let all: Vec<String> = used.iter().map(|e| e.1.clone()).collect();
        if !gone.is_empty() {
            self.tell(format!("\"{}\" uses {}, which this program no longer has. It was not loaded.", s.name, join_names(&gone)));
            return;
        }
        if !off.is_empty() {
            self.tell(format!(
                "\"{}\" uses {} boxes ({}), and {} not connected, so it was not loaded. Connect {} in the DG-LAB app and load it again.",
                s.name,
                all.len(),
                join_names(&all),
                join_names(&off) + if off.len() == 1 { " is" } else { " are" },
                if off.len() == 1 { "it" } else { "them" },
            ));
            return;
        }
        for l in self.lanes() {
            self.cancel_override(l, false);
        }
        self.session_stop();
        for (key, _, a, b) in &entries {
            match self.boxes.iter().position(|x| x.key == *key) {
                Some(bi) => self.apply_saved_box(bi, a, b),
                None => warn!("the session has box {key}, which this program does not have; skipping it"),
            }
        }
        self.session.length_s = s.length.min(MAX_SESSION_SECS);
        self.session.name = Some(s.name);
        if let Some(mut h) = s.holds {
            h.sanitize();
            self.cfg.holds = h;
            self.persist_config();
        }
    }

    fn persist_config(&mut self) {
        self.saved.prefs = self.cfg.prefs.clone();
        self.saved.holds = self.cfg.holds;
        self.saved.remote = self.cfg.remote;
        self.saved.buttons = self.cfg.buttons.clone();
        self.saved.library = self.library.index();
        if let Err(e) = self.dir.save_config(&self.saved) {
            warn!("could not write config.json: {e:#}");
        }
    }

    fn workspace(&self) -> Workspace {
        let ch = |l: Lane| crate::store::WsChannel { mode: self.lists[l].mode, items: self.entries(l), name: self.lists[l].name.clone() };
        let boxes = (0..self.boxes.len())
            .map(|b| {
                let bx = &self.boxes[b];
                crate::store::WsBox {
                    key: bx.key.clone(),
                    name: bx.name.clone(),
                    kind: bx.kind.type_name().into(),
                    ids: bx.ids.clone(),
                    a: ch(Lane { b, ch: Ch::A }),
                    b: ch(Lane { b, ch: Ch::B }),
                }
            })
            .collect();
        Workspace {
            version: 1,
            a: ch(Lane { b: 0, ch: Ch::A }),
            b: ch(Lane { b: 0, ch: Ch::B }),
            session: crate::store::WsSession { length: self.session.length_s, name: self.session.name.clone() },
            next_box: self.next_box_no,
            boxes,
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
        for l in self.lanes() {
            let (mode, entries) = (self.lists[l].mode, self.entries(l));
            let p = &mut self.lists[l];
            match p.name.clone().and_then(|n| self.library.playlists.find(&n).cloned()) {
                Some(s) => p.dirty = s.mode != mode || s.items != entries,
                None => {
                    p.name = None;
                    p.dirty = false;
                }
            }
        }
        match self.session.name.clone().and_then(|n| self.library.sessions.find(&n).cloned()) {
            Some(saved) => self.session.dirty = self.session_differs(&saved),
            None => {
                self.session.name = None;
                self.session.dirty = false;
            }
        }
    }

    /// The session as it is set now differs from the saved one: in length, or in any channel's playlist, or in a base level the
    /// saved session has (one it does not have cannot differ).
    fn session_differs(&self, saved: &SavedSession) -> bool {
        let channel_differs = |b: usize, ch: Ch, s: &SavedChannel| {
            let now = self.session_channel(Lane { b, ch });
            now.mode != s.mode || now.items != s.items || (s.base.is_some() && now.base.is_some() && now.base != s.base)
        };
        saved.length != self.session.length_s
            || saved.holds.is_some_and(|h| h != self.cfg.holds)
            || self.session_entries(saved).iter().any(|(key, _, a, b)| self.boxes.iter().position(|x| x.key == *key).is_some_and(|bi| channel_differs(bi, Ch::A, a) || channel_differs(bi, Ch::B, b)))
    }

    // ---------- after every message ----------

    fn after(&mut self, now: Instant) {
        self.update_ping(now);
        self.update_holds(0); // a command may have ended an item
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

    fn playlist_json(&self, l: Lane) -> Value {
        let p = &self.lists[l];
        json!({
            "name": p.name, "dirty": p.dirty, "held": p.held, "mode": p.mode,
            "status": p.status, "index": p.index(), "cursor": p.cursor,
            "order": p.passes.first().cloned().unwrap_or_default(),
            "nextOrder": if p.mode == Mode::Once { Vec::new() } else { p.passes.get(1).cloned().unwrap_or_default() },
            "pos": p.pos_ms as f64 / 1000.0,
            "items": p.items,
        })
    }

    fn override_json(&self, l: Lane) -> Value {
        match &self.ovs[l] {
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
            "sessions": self.library.sessions.iter().map(|s| {
                let ch = |c: &SavedChannel| json!({ "mode": c.mode, "items": entries(&c.items), "base": c.base });
                json!({
                    "name": s.name, "length": s.length, "box": s.box_key.clone().unwrap_or_else(|| self.boxes[0].key.clone()), "A": ch(&s.a), "B": ch(&s.b),
                    "boxes": s.boxes.iter().map(|b| json!({ "key": b.key, "name": b.name, "A": ch(&b.a), "B": ch(&b.b) })).collect::<Vec<_>>(),
                })
            }).collect::<Vec<_>>(),
            "overrides": self.library.overrides.iter().map(|o| json!({
                "name": o.name, "ch": o.ch, "delta": o.delta, "dur": o.dur, "wf": o.wf, "every": o.every, "times": o.times,
            })).collect::<Vec<_>>(),
        })
    }

    pub fn state_json(&self) -> Value {
        let tid = self.controller_id.clone().unwrap_or_default();
        let (base, iface, ip, via) = self.pairing_route();
        let url = if tid.is_empty() { String::new() } else { format!("{base}?tid={tid}") };
        // The page loads the QR image from this address, and a browser keeps an image it has loaded for an address it has seen, so the
        // address has to change whenever the code does: it carries a short hash of what the code says.
        let qr = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            url.hash(&mut h);
            format!("/api/qr.svg?tid={tid}&v={:08x}", h.finish() as u32)
        };
        // the top-level device, channels, playlists and overrides are the first box's, which is all a page that knows
        // of one box needs; `boxes` has them for every box
        json!({
            "t": "state",
            "state": {
                "link": self.link(),
                "clockRate": 1,
                "pairing": { "url": url, "qr": qr, "controllerId": tid, "iface": iface, "ip": ip, "via": via },
                "remote": self.remote_json(),
                "app": { "clientId": self.clients.first().map_or("", |c| c.id.as_str()), "ping": self.ping_json() },
                "buttons": self.cfg.buttons,
                "notice": self.notice.as_ref().map(|n| json!({ "seq": n.seq, "text": n.text })),
                "phone": { "press": self.press.as_ref().map(|p| json!({ "seq": p.seq, "button": p.button, "text": p.text, "ok": p.ok })) },
                "device": self.device_json(0),
                "limits": { "ceiling": self.max(), "hardware": HARDWARE_MAX },
                "prefs": self.cfg.prefs,
                "holdSettings": self.cfg.holds,
                "channels": self.both(0, |l| self.chan_json(l)),
                "boxes": (0..self.boxes.len()).map(|b| self.box_json(b)).collect::<Vec<_>>(),
                "devices": self.devices_json(),
                "saved": self.saved_json(),
                "session": self.session_json(),
                "playlists": self.both(0, |l| self.playlist_json(l)),
                "overrides": self.both(0, |l| self.override_json(l)),
                "config": { "dir": self.dir_display(), "library": self.library.index() },
            }
        })
    }

    /// What the app says about a channel's limits and state, or null if it has not said.
    fn limit_json(&self, l: Lane) -> Value {
        let key = if l.ch == Ch::A { "channelA" } else { "channelB" };
        let Some(c) = self.active_device(l.b).and_then(|d| d.slot_state.get(key)).filter(|c| c.as_object().is_some_and(|o| !o.is_empty())) else { return Value::Null };
        json!({
            "cap": self.device_cap(l),
            "absolute": c.pointer("/comfortLimit/absoluteMax"),
            "comfort": c.pointer("/comfortLimit/comfortMax"),
            "muted": c.get("isMuted").and_then(Value::as_bool).unwrap_or(false),
            "overheat": c.pointer("/comfortLimit/overheat").and_then(Value::as_bool).unwrap_or(false),
            "overheatPercent": c.pointer("/comfortLimit/overheatPercent"),
            "warmUp": c.get("warmUpScale"),
        })
    }

    /// Time left of the item that is playing. None when nothing is moving it on.
    fn item_left_ms(&self, l: Lane) -> Option<u64> {
        let p = &self.lists[l];
        if !self.ready(l.b) || p.status != PlStatus::Playing || p.held {
            return None;
        }
        p.cur().map(|i| (i.dur as u64 * 1000).saturating_sub(p.pos_ms))
    }

    /// How long the step a hold is in has left, and what follows it: "base", "climb", "level" (the climb is over), or,
    /// when the item ends first, "next" or "finished". Worked out here so that the page only has to show it.
    fn hold_left(&self, l: Lane, h: &Hold) -> (u64, &'static str) {
        let p = &self.lists[l];
        let another = p.mode != Mode::Once || p.cursor + 1 < p.passes.first().map_or(0, Vec::len);
        let after_item = if another { "next" } else { "finished" };
        let item = self.item_left_ms(l).unwrap_or(u64::MAX);
        let whole = h.step_ms(&self.cfg.holds).saturating_sub(h.elapsed_ms);
        if h.kind != HoldKind::Backoff {
            return if item < whole { (item, after_item) } else { (whole, if h.ramping { "level" } else { "climb" }) };
        }
        let floor = h.end_in_ms(); // an item ending does not cut it shorter than this
        if h.free {
            (whole, "base")
        } else if h.item_over {
            // the item has already ended, so what follows it is what is there now
            (floor, if p.status == PlStatus::Stopped { "finished" } else { "next" })
        } else {
            let left = whole.min(item.max(floor));
            (left, if left < whole { after_item } else { "base" })
        }
    }

    fn hold_json(&self, l: Lane) -> Value {
        match &self.chans[l].hold {
            None => Value::Null,
            Some(h) => {
                let (left, then) = self.hold_left(l, h);
                json!({
                    "kind": h.kind, "phase": if h.ramping { "ramp" } else { "hold" }, "free": h.free,
                    // seconds: in this step so far, left of it, and until "End early" can act on a Backoff
                    "elapsed": h.elapsed_ms as f64 / 1000.0, "left": left as f64 / 1000.0, "endIn": h.end_in_ms() as f64 / 1000.0,
                    "then": then, "canEnd": h.can_end(),
                    // the level it asks for now, where its climb started, and the item's level it goes back to
                    "output": self.plain_target(l), "from": h.from, "to": self.item_target(l),
                })
            }
        }
    }

    fn chan_json(&self, l: Lane) -> Value {
        let c = &self.chans[l];
        let dev = self.active_device(l.b);
        json!({
            "cap": self.cap(l),
            "limit": self.limit_json(l),
            "base": c.base, "level": c.level.unwrap_or(0), "target": self.goal(l).unwrap_or_else(|| c.level.unwrap_or(0)),
            "hold": self.hold_json(l), "atBase": c.at_base,
            // where a Defer pressed now would put the channel
            "deferTo": self.defer_from(l, self.defer_reference(l)),
            "circuit": dev.and_then(|d| d.props.get(if l.ch == Ch::A { "channelAStatus" } else { "channelBStatus" })).and_then(Value::as_u64),
        })
    }

    fn device_json(&self, b: usize) -> Value {
        let dev = self.active_device(b);
        json!({
            "name": dev.map_or(self.boxes[b].kind.label(), |d| d.name.as_str()),
            "slotId": self.boxes[b].active.as_ref().map_or("", |a| a.slot.as_str()),
            // the app sends 0 for a battery it has not read, along with zeros for the version and label
            "battery": dev.and_then(|d| d.props.get("power")).filter(|p| p.as_u64() != Some(0)).cloned().unwrap_or(Value::Null),
        })
    }

    /// Something for each of a box's two channels, as `{ "A": ..., "B": ... }`.
    fn both(&self, b: usize, f: impl Fn(Lane) -> Value) -> Value {
        json!({ "A": f(Lane { b, ch: Ch::A }), "B": f(Lane { b, ch: Ch::B }) })
    }

    /// Everything the page shows about one box.
    /// Every device the apps report as connected over Bluetooth, driven by this program or not: what `dgctl.py --detect`
    /// shows. `box` is the key of the box it is, or null for a device this program cannot drive (an Opossum, say).
    fn devices_json(&self) -> Value {
        let mut out = Vec::new();
        for c in &self.clients {
            for d in &c.devices {
                if d.slot_state.get("hasDevice").and_then(Value::as_bool) != Some(true) {
                    continue;
                }
                let key = self.boxes.iter().find(|b| b.active.as_ref().is_some_and(|a| a.client == c.id && a.slot == d.slot_id)).map(|b| b.key.clone());
                out.push(json!({
                    "app": c.id, "slotId": d.slot_id, "name": d.name, "type": d.kind,
                    "label": Kind::from_type(&d.kind).map(Kind::label), "box": key,
                    "battery": d.props.get("power").filter(|p| p.as_u64() != Some(0)).cloned().unwrap_or(Value::Null),
                }));
            }
        }
        Value::Array(out)
    }

    fn box_json(&self, b: usize) -> Value {
        let bx = &self.boxes[b];
        json!({
            "key": bx.key, "name": bx.name, "type": bx.kind.type_name(), "label": bx.kind.label(),
            "connected": bx.active.is_some(), "app": bx.active.as_ref().map(|a| a.client.as_str()), "ids": bx.ids,
            "device": self.device_json(b),
            "channels": self.both(b, |l| self.chan_json(l)),
            "playlists": self.both(b, |l| self.playlist_json(l)),
            "overrides": self.both(b, |l| self.override_json(l)),
        })
    }

    fn session_json(&self) -> Value {
        json!({
            "name": self.session.name, "dirty": self.session.dirty, "length": self.session.length_s,
            "status": self.session.status.name(), "elapsed": self.session.elapsed_ms as f64 / 1000.0,
            // whether the saved copy holds levels; false for a session saved before they were kept, null when it is not saved
            "levels": self.session.name.as_ref().and_then(|n| self.library.sessions.find(n)).map(SavedSession::has_levels),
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
        let pl = |l: Lane| {
            let p = &self.lists[l];
            json!({
                "index": p.index(), "cursor": p.cursor, "order": p.passes.first().cloned().unwrap_or_default(),
                "nextOrder": if p.mode == Mode::Once { Vec::new() } else { p.passes.get(1).cloned().unwrap_or_default() },
                "pos": p.pos_ms as f64 / 1000.0, "status": p.status,
            })
        };
        let boxes: Vec<Value> = (0..self.boxes.len())
            .map(|b| {
                json!({
                    "key": self.boxes[b].key, "playlists": self.both(b, pl), "overrides": self.both(b, |l| self.override_json(l)),
                    "holds": self.both(b, |l| self.hold_json(l)),
                })
            })
            .collect();
        json!({
            "t": "tick", "clockRate": 1,
            "session": { "status": self.session.status.name(), "elapsed": self.session.elapsed_ms as f64 / 1000.0 },
            "playlists": self.both(0, pl),
            "overrides": self.both(0, |l| self.override_json(l)),
            "holds": self.both(0, |l| self.hold_json(l)),
            "boxes": boxes,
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
        self.lists[Lane { b: 0, ch }].total_ms()
    }
}

/// "Box 1", "Box 1 and Box 2", "Box 1, Box 2 and Box 3".
fn join_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {}", init.join(", "), last),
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

#[cfg(test)]
#[path = "engine_multibox_tests.rs"]
mod multibox_tests;
