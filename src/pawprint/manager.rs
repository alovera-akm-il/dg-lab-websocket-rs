//! Keeps the Pawprints: the saved list, finding them when they switch on, connecting by itself, watching each link, and telling the
//! page. One task owns everything; scans and links run in tasks of their own and report back by message.
//!
//! Nothing here can change a level on a box. Phase 2 adds the rules, which will act through the engine's own commands.

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use super::{
    backend::{Backend, Found, LinkEvent},
    proto::{self, Report, Sample},
    rules::{Rule, RuleRt},
    store::{self, Saved, SavedPaw},
};
use crate::{config::ConfigDir, engine::EngineMsg};

/// The console's side: rules send the same commands the page does, and the boxes are read from its state.
#[derive(Clone)]
pub struct Console {
    pub tx: mpsc::UnboundedSender<EngineMsg>,
    pub state: watch::Receiver<Arc<str>>,
}

/// What the page asks of the Pawprints.
#[derive(Debug, PartialEq)]
pub enum PawCmd {
    /// Look for Pawprints that are not saved yet.
    Scan,
    /// Save one found by a scan and connect it.
    Pair { addr: String },
    Connect { id: String },
    Disconnect { id: String },
    Forget { id: String },
    Rename { id: String, name: String },
    Auto { id: String, on: bool },
    /// Flash its lights white for two seconds, to tell which one it is.
    Identify { id: String },
    /// Switch every rule on or off. Off means they only log what they would do.
    Arm { on: bool },
    /// The most the Pawprints' rules may add to a channel in total.
    Cap { value: i32 },
    /// What happens when a Pawprint with rules loses its link: `stop`, `keep` or `lower`.
    Loss { mode: String },
    /// A new rule (id 0) or a changed one.
    RuleSave { rule: Box<Rule> },
    RuleDelete { id: u32 },
    RuleToggle { id: u32, on: bool },
    /// Run one rule's action once as a dry run: it logs what it would do and sends nothing.
    RuleTry { id: u32 },
    Shutdown,
}

impl PawCmd {
    /// A command from the page (`{ "cmd": "pawScan", "arg": {...} }`), or `None` if it is not one of these.
    pub fn from_ui(v: &Value) -> Option<PawCmd> {
        let cmd = v.get("cmd")?.as_str()?;
        let arg = v.get("arg").cloned().unwrap_or(Value::Null);
        let s = |k: &str| arg.get(k).and_then(Value::as_str).map(str::to_string);
        Some(match cmd {
            "pawScan" => PawCmd::Scan,
            "pawPair" => PawCmd::Pair { addr: s("addr")? },
            "pawConnect" => PawCmd::Connect { id: s("id")? },
            "pawDisconnect" => PawCmd::Disconnect { id: s("id")? },
            "pawForget" => PawCmd::Forget { id: s("id")? },
            "pawRename" => PawCmd::Rename { id: s("id")?, name: s("name")? },
            "pawAuto" => PawCmd::Auto { id: s("id")?, on: arg.get("on").and_then(Value::as_bool)? },
            "pawIdentify" => PawCmd::Identify { id: s("id")? },
            "pawArm" => PawCmd::Arm { on: arg.get("on").and_then(Value::as_bool)? },
            "pawCap" => PawCmd::Cap { value: arg.get("value").and_then(Value::as_i64)? as i32 },
            "pawLoss" => PawCmd::Loss { mode: s("mode")? },
            "pawRuleSave" => PawCmd::RuleSave { rule: Box::new(serde_json::from_value(arg.get("rule")?.clone()).ok()?) },
            "pawRuleDelete" => PawCmd::RuleDelete { id: arg.get("id").and_then(Value::as_u64)? as u32 },
            "pawRuleToggle" => PawCmd::RuleToggle { id: arg.get("id").and_then(Value::as_u64)? as u32, on: arg.get("on").and_then(Value::as_bool)? },
            "pawRuleTry" => PawCmd::RuleTry { id: arg.get("id").and_then(Value::as_u64)? as u32 },
            _ => return None,
        })
    }

    pub fn is_paw(v: &Value) -> bool {
        v.get("cmd").and_then(Value::as_str).is_some_and(|c| c.starts_with("paw"))
    }
}

/// What the web layer needs from the Pawprints.
#[derive(Clone)]
pub struct PawHandle {
    pub tx: mpsc::UnboundedSender<PawCmd>,
    /// The live readings (`{"t":"paw",...}`) and every change to the list (`{"t":"pawprints",...}`), as JSON text.
    pub events: broadcast::Sender<Arc<str>>,
    /// The latest `pawprints` message, for a page that has just connected.
    pub latest: watch::Receiver<Arc<str>>,
}

/// How often things happen. The tests shorten them.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// Between looks for saved Pawprints that are not connected.
    pub watch_every: Duration,
    pub scan_secs: f32,
    pub connect_timeout: Duration,
    /// The pause after the first command, before the raw reports are asked for.
    pub after_first_command: Duration,
    /// No report for this long and the link is checked.
    pub silence: Duration,
    /// No report for this long and the link is dropped, even if the system still says connected.
    pub dead: Duration,
    pub publish_every: Duration,
    /// How often the raw-report command and the light colour are sent again while connected. A Pawprint that hears nothing from us
    /// for a while may hang up.
    pub keepalive: Duration,
    /// How often a Pawprint that was lost a moment ago is looked for, for the first two minutes (then `watch_every`).
    pub recover_every: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            watch_every: Duration::from_secs(5),
            scan_secs: 2.5,
            connect_timeout: Duration::from_secs(20),
            after_first_command: Duration::from_millis(200),
            silence: Duration::from_millis(proto::SILENCE_MS),
            dead: Duration::from_secs(5),
            publish_every: Duration::from_millis(250),
            keepalive: Duration::from_secs(8),
            recover_every: Duration::from_millis(1500),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    /// Not heard. Looked for again every few seconds if it connects by itself.
    Waiting,
    /// Heard, and not being connected (it does not connect by itself, or it was disconnected by the person).
    Seen,
    Connecting,
    Connected,
    /// It was connected and the link dropped.
    Lost,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Waiting => "waiting",
            Status::Seen => "seen",
            Status::Connecting => "connecting",
            Status::Connected => "connected",
            Status::Lost => "lost",
        }
    }
}

struct LinkCtl {
    epoch: u64,
    write: mpsc::UnboundedSender<Vec<u8>>,
    stop: Option<oneshot::Sender<()>>,
}

struct Dev {
    saved: SavedPaw,
    status: Status,
    battery: Option<u8>,
    rssi: Option<i16>,
    last_seen: Option<Instant>,
    link: Option<LinkCtl>,
    /// The person disconnected it: it stays so until they connect it again.
    held_off: bool,
    last_seq: Option<u8>,
    prev_button: bool,
    up_at: Option<Instant>,
    lost_at: Option<Instant>,
    reports: u64,
    missed: u64,
    error: Option<String>,
    // what led up to a drop, for the log (reset when a link comes up)
    last_report: Option<Instant>,
    last_move: Option<Instant>,
    last_press: Option<Instant>,
    last_acc: u8,
    /// How long between reports, for the last ten seconds: `(when it arrived, milliseconds since the one before)`.
    gaps: VecDeque<(Instant, u64)>,
    pings: u32,
    ping_failed: u32,
    last_ping: Option<Instant>,
    /// The signal strength the system gave at a keepalive, and when.
    link_rssi: Option<(i16, Instant)>,
}

/// Movement at or above this counts as the Pawprint being moved (the rules' default for "still" is below 4).
const MOVED: u8 = 4;

impl Dev {
    fn new(saved: SavedPaw) -> Self {
        Dev { saved, status: Status::Waiting, battery: None, rssi: None, last_seen: None, link: None, held_off: false, last_seq: None, prev_button: false, up_at: None, lost_at: None, reports: 0, missed: 0, error: None,
            last_report: None, last_move: None, last_press: None, last_acc: 0, gaps: VecDeque::new(), pings: 0, ping_failed: 0, last_ping: None, link_rssi: None }
    }

    /// Forgets the history of the last link.
    fn fresh_link(&mut self, now: Instant) {
        self.last_seq = None;
        self.reports = 0;
        self.missed = 0;
        self.last_report = Some(now);
        self.last_move = Some(now);
        self.last_press = None;
        self.last_acc = 0;
        self.gaps.clear();
        self.pings = 0;
        self.ping_failed = 0;
        self.last_ping = None;
        self.link_rssi = None;
    }

    /// One report in: the gaps, the last movement and the last press.
    fn note_report(&mut self, s: &Sample, rise: bool, now: Instant) {
        if let Some(t) = self.last_report {
            self.gaps.push_back((now, now.duration_since(t).as_millis() as u64));
        }
        while self.gaps.front().is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(10)) {
            self.gaps.pop_front();
        }
        self.last_report = Some(now);
        self.last_acc = s.acc;
        if s.acc >= MOVED {
            self.last_move = Some(now);
        }
        if rise {
            self.last_press = Some(now);
        }
    }

    /// What was going on when the link went, as one line for the log. `others` is how many other Pawprints are connected and how many
    /// are being connected; `scanning` is whether a look for Pawprints was running.
    fn drop_detail(&self, now: Instant, others: (usize, usize), scanning: bool) -> String {
        let ago = |t: Option<Instant>| t.map_or("never".to_string(), |t| format!("{:.1} s ago", now.duration_since(t).as_secs_f64()));
        let worst = self.gaps.iter().map(|g| g.1).max().unwrap_or(0);
        let slow = self.gaps.iter().filter(|g| g.1 > 250).count();
        let signal = self.link_rssi.map_or("not known".to_string(), |(r, t)| format!("{r} dBm, read {:.0} s ago", now.duration_since(t).as_secs_f64()));
        format!(
            "last reading {}; in the 10 s before, the longest wait between readings was {worst} ms and {slow} were over 250 ms; movement {} (last moved {}, last pressed {}); signal {signal}; keepalives {} sent, {} failed, last {}; other Pawprints: {} connected, {} connecting; looking for Pawprints: {}",
            ago(self.last_report),
            self.last_acc,
            ago(self.last_move),
            ago(self.last_press),
            self.pings,
            self.ping_failed,
            ago(self.last_ping),
            others.0,
            others.1,
            if scanning { "yes" } else { "no" },
        )
    }
}

enum Internal {
    Scanned { for_pair: bool, result: Result<Vec<Found>, String> },
    Up { addr: String, epoch: u64 },
    Report { addr: String, epoch: u64, report: Report },
    Down { addr: String, epoch: u64, reason: String, was_up: bool },
    /// A keepalive was sent: whether the writes worked, and the signal strength the system had.
    Ping { addr: String, epoch: u64, ok: bool, rssi: Option<i16> },
}

struct Manager {
    dir: ConfigDir,
    backend: Arc<dyn Backend>,
    timing: Timing,
    saved: Saved,
    devs: Vec<Dev>,
    internal_tx: mpsc::UnboundedSender<Internal>,
    events: broadcast::Sender<Arc<str>>,
    latest: watch::Sender<Arc<str>>,
    scanning: bool,
    found: Vec<Found>,
    /// A scan is running because the page asked for one (as opposed to the watch for saved Pawprints).
    pair_scan: bool,
    next_gen: u64,
    last_watch: Instant,
    last_publish: Instant,
    dirty: bool,
    note: Option<String>,
    // rules
    console: Option<Console>,
    slots: Vec<Slot>,
    /// Rules start off every run, and are never saved on.
    armed: bool,
    /// What the rules have added to each channel's base level, by `box-1/A`; it is forgotten when the level is back at 0.
    bumped: HashMap<String, i32>,
    /// What each rule has added to the base level of a channel (`(rule, "box-1/A")`): the total, and in how many steps. It is
    /// forgotten with `bumped`.
    given: HashMap<(u32, String), (i32, u32)>,
    /// The channels with an override a Pawprint rule started.
    mine: std::collections::HashSet<String>,
    /// The temporary changes rules have stacked on a channel, by `box-1/A`.
    stacks: HashMap<String, Stack>,
    stack_check: Instant,
    log: VecDeque<LogRow>,
}

/// Temporary changes from one kind of trigger. Each time the trigger repeats its change is added and the time starts again for the
/// whole stack. The console's override command holds only one change per channel, so the total is sent as that one.
struct Stack {
    kind: String,
    wf: String,
    items: Vec<StackItem>,
    /// What was last sent, and when.
    sent: i32,
    sent_at: Instant,
}

struct StackItem {
    rule: u32,
    delta: i32,
    ends: Instant,
}

struct Slot {
    rule: Rule,
    rt: RuleRt,
    fired: u32,
    last: Option<Instant>,
    /// Whether the running start of a lasting rule was acted on (it may have been held back).
    applied: bool,
    follow_at: Option<Instant>,
    ramp_at: Option<Instant>,
}

struct LogRow {
    at: u64,
    kind: &'static str,
    text: String,
}

/// Starts the Pawprint manager. It runs until `PawCmd::Shutdown`.
pub fn spawn(dir: ConfigDir, backend: Arc<dyn Backend>, timing: Timing, console: Option<Console>) -> PawHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    let (events, _) = broadcast::channel(256);
    let (latest, latest_rx) = watch::channel::<Arc<str>>(Arc::from(""));
    let (internal_tx, internal_rx) = mpsc::unbounded_channel();
    let saved = store::load(&dir);
    let devs = saved.pawprints.iter().cloned().map(Dev::new).collect();
    let now = Instant::now();
    let mut m = Manager {
        dir,
        backend,
        timing,
        saved,
        devs,
        internal_tx,
        events: events.clone(),
        latest,
        scanning: false,
        found: Vec::new(),
        pair_scan: false,
        next_gen: 0,
        last_watch: now - timing.watch_every,
        last_publish: now,
        dirty: true,
        note: None,
        console,
        slots: Vec::new(),
        armed: false,
        bumped: HashMap::new(),
        given: HashMap::new(),
        mine: Default::default(),
        stacks: HashMap::new(),
        stack_check: now,
        log: VecDeque::new(),
    };
    m.slots = m.saved.rules.iter().cloned().map(Slot::new).collect();
    m.publish(now);
    tokio::spawn(async move { m.run(rx, internal_rx).await });
    PawHandle { tx, events, latest: latest_rx }
}

impl Manager {
    async fn run(&mut self, mut rx: mpsc::UnboundedReceiver<PawCmd>, mut internal: mpsc::UnboundedReceiver<Internal>) {
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                cmd = rx.recv() => match cmd {
                    Some(PawCmd::Shutdown) | None => break,
                    Some(c) => self.command(c),
                },
                Some(msg) = internal.recv() => self.internal(msg),
                _ = tick.tick() => {}
            }
            let now = Instant::now();
            self.watch(now);
            self.stacks_tick(now);
            // a changed list goes out at once; an unchanged one every two seconds, so a page that joined late has it soon
            if (self.dirty && now.duration_since(self.last_publish) >= self.timing.publish_every) || now.duration_since(self.last_publish) >= Duration::from_secs(2) {
                self.publish(now);
            }
        }
        for d in &mut self.devs {
            if let Some(mut l) = d.link.take()
                && let Some(s) = l.stop.take()
            {
                let _ = s.send(());
            }
        }
    }

    // ---------- commands from the page ----------

    fn index(&self, id: &str) -> Option<usize> {
        self.devs.iter().position(|d| d.saved.addr == store::normalise(id))
    }

    fn command(&mut self, c: PawCmd) {
        match c {
            PawCmd::Scan => self.start_scan(true),
            PawCmd::Pair { addr } => {
                let i = self.saved.add(&addr);
                if i == self.devs.len() {
                    self.devs.push(Dev::new(self.saved.pawprints[i].clone()));
                }
                self.found.retain(|f| f.addr != store::normalise(&addr));
                self.save();
                info!("Pawprint {} saved as {:?}", self.devs[i].saved.addr, self.devs[i].saved.name);
                self.devs[i].held_off = false;
                self.start_connect(i);
            }
            PawCmd::Connect { id } => {
                if let Some(i) = self.index(&id) {
                    self.devs[i].held_off = false;
                    if !matches!(self.devs[i].status, Status::Connected | Status::Connecting) {
                        self.start_connect(i);
                    }
                }
            }
            PawCmd::Disconnect { id } => {
                if let Some(i) = self.index(&id) {
                    self.devs[i].held_off = true;
                    self.stop_link(i);
                    self.devs[i].status = Status::Seen;
                    info!("Pawprint {:?} disconnected by the person", self.devs[i].saved.name);
                }
            }
            PawCmd::Forget { id } => {
                if let Some(i) = self.index(&id) {
                    self.stop_link(i);
                    let d = self.devs.remove(i);
                    self.saved.pawprints.retain(|w| w.addr != d.saved.addr);
                    self.save();
                    info!("Pawprint {:?} ({}) forgotten", d.saved.name, d.saved.addr);
                }
            }
            PawCmd::Rename { id, name } => {
                let name = name.trim().chars().take(40).collect::<String>();
                if let (Some(i), false) = (self.index(&id), name.is_empty()) {
                    self.devs[i].saved.name = name.clone();
                    self.saved.pawprints[i].name = name;
                    self.save();
                }
            }
            PawCmd::Auto { id, on } => {
                if let Some(i) = self.index(&id) {
                    self.devs[i].saved.auto = on;
                    self.saved.pawprints[i].auto = on;
                    self.save();
                }
            }
            PawCmd::Identify { id } => {
                if let Some(l) = self.index(&id).and_then(|i| self.devs[i].link.as_ref()) {
                    let _ = l.write.send(proto::lights(7).to_vec());
                    let w = l.write.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        let _ = w.send(proto::lights(proto::RESTING_COLOUR).to_vec());
                    });
                }
            }
            PawCmd::Arm { on } => self.arm(on),
            PawCmd::Cap { value } => {
                self.saved.cap = value.clamp(0, 100);
                self.save();
                // a stack that was over the new limit is brought down to it now
                self.restack(Instant::now());
                self.note_log("info", format!("The Pawprints may now add at most +{} to a channel", self.saved.cap));
            }
            PawCmd::Loss { mode } => {
                if matches!(mode.as_str(), "stop" | "keep" | "lower") {
                    self.saved.on_loss = mode;
                    self.save();
                }
            }
            PawCmd::RuleSave { rule } => self.rule_save(*rule),
            PawCmd::RuleDelete { id } => self.rule_delete(id),
            PawCmd::RuleToggle { id, on } => self.rule_toggle(id, on),
            PawCmd::RuleTry { id } => self.rule_try(id),
            PawCmd::Shutdown => {}
        }
        self.dirty = true;
    }

    fn save(&self) {
        store::save(&self.dir, &self.saved);
    }

    // ---------- looking, connecting ----------

    fn start_scan(&mut self, for_pair: bool) {
        if self.scanning {
            // a look is already running; the page's one will use its result too
            self.pair_scan |= for_pair;
            return;
        }
        self.scanning = true;
        self.pair_scan = for_pair;
        if for_pair {
            self.found.clear();
        }
        let (backend, tx, secs) = (self.backend.clone(), self.internal_tx.clone(), self.timing.scan_secs);
        tokio::spawn(async move {
            let result = backend.scan(secs).await;
            let _ = tx.send(Internal::Scanned { for_pair, result });
        });
        self.dirty = true;
    }

    /// Finds the saved Pawprints that should be connected: a look every few seconds while one that connects by itself is not up.
    fn watch(&mut self, now: Instant) {
        let wanted = self.devs.iter().any(|d| matches!(d.status, Status::Waiting | Status::Seen | Status::Lost));
        // one that was up a moment ago is looked for much more often: it usually comes back as soon as it advertises again
        let recent = self.devs.iter().any(|d| d.status == Status::Lost && d.lost_at.is_some_and(|t| now.duration_since(t) < Duration::from_secs(120)));
        let every = if recent { self.timing.recover_every.min(self.timing.watch_every) } else { self.timing.watch_every };
        if wanted && !self.scanning && now.duration_since(self.last_watch) >= every {
            self.last_watch = now;
            self.start_scan(false);
        }
    }

    fn start_connect(&mut self, i: usize) {
        self.stop_link(i);
        self.next_gen += 1;
        let epoch = self.next_gen;
        let (wtx, wrx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let d = &mut self.devs[i];
        d.status = Status::Connecting;
        d.error = None;
        d.link = Some(LinkCtl { epoch, write: wtx, stop: Some(stop_tx) });
        let (backend, tx, addr, t) = (self.backend.clone(), self.internal_tx.clone(), d.saved.addr.clone(), self.timing);
        tokio::spawn(run_link(backend, addr, epoch, tx, wrx, stop_rx, t));
        self.dirty = true;
    }

    fn stop_link(&mut self, i: usize) {
        if let Some(mut l) = self.devs[i].link.take()
            && let Some(s) = l.stop.take()
        {
            let _ = s.send(());
        }
    }

    // ---------- what the tasks report ----------

    fn internal(&mut self, msg: Internal) {
        let now = Instant::now();
        match msg {
            Internal::Scanned { for_pair, result } => {
                self.scanning = false;
                match result {
                    Err(e) => {
                        warn!("looking for Pawprints failed: {e}");
                        self.note = Some(e);
                    }
                    Ok(found) => {
                        self.note = None;
                        for f in &found {
                            if let Some(i) = self.index(&f.addr) {
                                let d = &mut self.devs[i];
                                d.rssi = f.rssi;
                                if f.fresh() {
                                    d.last_seen = Some(now);
                                }
                            }
                        }
                        // the ones to connect by themselves
                        let go: Vec<usize> = (0..self.devs.len())
                            .filter(|&i| {
                                let d = &self.devs[i];
                                d.saved.auto && !d.held_off && matches!(d.status, Status::Waiting | Status::Seen | Status::Lost) && found.iter().any(|f| f.addr == d.saved.addr && f.fresh())
                            })
                            .collect();
                        for i in go {
                            info!("Pawprint {:?} is switched on: connecting", self.devs[i].saved.name);
                            self.start_connect(i);
                        }
                        // the ones not connecting: heard (switched on) or not
                        for d in &mut self.devs {
                            if matches!(d.status, Status::Waiting | Status::Seen) {
                                d.status = if found.iter().any(|f| f.addr == d.saved.addr && f.fresh()) { Status::Seen } else { Status::Waiting };
                            }
                        }
                        if for_pair || self.pair_scan {
                            self.found = found.into_iter().filter(|f| f.fresh() && self.saved.find(&f.addr).is_none()).collect();
                        }
                    }
                }
                self.pair_scan = false;
            }
            Internal::Up { addr, epoch } => {
                if let Some(i) = self.live_index(&addr, epoch) {
                    let d = &mut self.devs[i];
                    d.status = Status::Connected;
                    d.error = None;
                    d.fresh_link(now);
                    d.last_seen = Some(now);
                    d.up_at = Some(now);
                    d.lost_at = None;
                    info!("Pawprint {:?} connected", d.saved.name);
                }
            }
            Internal::Report { addr, epoch, report } => {
                let Some(i) = self.live_index(&addr, epoch) else { return };
                match report {
                    Report::Status { battery, .. } => self.devs[i].battery = Some(battery),
                    Report::Raw(s) => self.sample(i, s, now),
                    Report::Other(b) => debug!("Pawprint {:?} sent something this program does not use: {:02x?}", self.devs[i].saved.name, b),
                }
            }
            Internal::Ping { addr, epoch, ok, rssi } => {
                if let Some(i) = self.live_index(&addr, epoch) {
                    let d = &mut self.devs[i];
                    d.pings += 1;
                    d.ping_failed += u32::from(!ok);
                    d.last_ping = Some(now);
                    if let Some(r) = rssi {
                        d.link_rssi = Some((r, now));
                    }
                    debug!("keepalive to {:?}: {}, signal {:?}", d.saved.name, if ok { "sent" } else { "a write failed" }, rssi);
                }
                // nothing the page shows has changed
                return;
            }
            Internal::Down { addr, epoch, reason, was_up } => {
                if let Some(i) = self.live_index(&addr, epoch) {
                    let others = (
                        self.devs.iter().enumerate().filter(|(j, o)| *j != i && o.status == Status::Connected).count(),
                        self.devs.iter().enumerate().filter(|(j, o)| *j != i && o.status == Status::Connecting).count(),
                    );
                    let detail = self.devs[i].drop_detail(now, others, self.scanning);
                    let d = &mut self.devs[i];
                    d.link = None;
                    let requested = d.held_off;
                    d.status = if requested { Status::Seen } else if was_up { Status::Lost } else { Status::Waiting };
                    d.error = (!requested).then(|| reason.clone());
                    let lived = d.up_at.take().map_or(0, |t| now.duration_since(t).as_secs());
                    if was_up && !requested {
                        d.lost_at = Some(now);
                        warn!("Pawprint {:?} lost its link after {lived} s ({} readings, {} missed, battery {:?}): {reason}. Before it went: {detail}", d.saved.name, d.reports, d.missed, d.battery);
                        self.lost_link(&addr);
                    } else if !was_up && !requested {
                        info!("Pawprint {:?} did not connect: {reason}", d.saved.name);
                    }
                }
            }
        }
        self.dirty = true;
    }

    /// The device for a message, if the message is from its current link (an older link's late messages are ignored).
    fn live_index(&self, addr: &str, epoch: u64) -> Option<usize> {
        let i = self.index(addr)?;
        (self.devs[i].link.as_ref()?.epoch == epoch).then_some(i)
    }

    fn sample(&mut self, i: usize, s: Sample, _now: Instant) {
        let d = &mut self.devs[i];
        if let Some(prev) = d.last_seq {
            d.missed += proto::missed(prev, s.seq) as u64;
        }
        d.last_seq = Some(s.seq);
        d.reports += 1;
        let (addr, rise) = (d.saved.addr.clone(), s.button && !d.prev_button);
        d.prev_button = s.button;
        d.note_report(&s, rise, _now);
        if self.events.receiver_count() > 0 {
            let r = s.row();
            let _ = self.events.send(Arc::from(json!({ "t": "paw", "id": addr, "s": r }).to_string()));
        }
        self.on_sample(&addr, &s, rise, _now);
    }

    // ---------- telling the page ----------

    pub fn snapshot(&self, now: Instant) -> Value {
        let list: Vec<Value> = self
            .devs
            .iter()
            .map(|d| {
                json!({
                    "id": d.saved.addr,
                    "name": d.saved.name,
                    "model": proto::NAMES[0],
                    "auto": d.saved.auto,
                    "status": d.status.name(),
                    "battery": d.battery,
                    "rssi": d.rssi,
                    "reports": d.reports,
                    "missed": d.missed,
                    "seenAgo": d.last_seen.map(|t| now.duration_since(t).as_secs()),
                    "error": d.error,
                })
            })
            .collect();
        json!({
            "t": "pawprints",
            "backend": self.backend.name(),
            "pawprints": list,
            "scan": { "running": self.scanning && self.pair_scan, "found": self.found.iter().map(|f| json!({ "addr": f.addr, "rssi": f.rssi })).collect::<Vec<_>>() },
            "note": self.note,
            "rules": self.slots.iter().map(|k| {
                let mut v = k.json(now);
                v["rt"]["stack"] = self.stack_of(k.rule.id);
                v
            }).collect::<Vec<_>>(),
            "armed": self.armed,
            "cap": self.saved.cap,
            "onLoss": self.saved.on_loss,
            "console": self.console.is_some(),
            "log": self.log.iter().map(|r| json!({ "at": r.at, "kind": r.kind, "text": r.text })).collect::<Vec<_>>(),
        })
    }

    fn publish(&mut self, now: Instant) {
        self.dirty = false;
        self.last_publish = now;
        let text: Arc<str> = Arc::from(self.snapshot(now).to_string());
        let _ = self.latest.send(text.clone());
        let _ = self.events.send(text);
    }
}

/// One Pawprint's connection, from connecting to the link going down.
async fn run_link(
    backend: Arc<dyn Backend>,
    addr: String,
    epoch: u64,
    tx: mpsc::UnboundedSender<Internal>,
    mut write_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    mut stop: oneshot::Receiver<()>,
    t: Timing,
) {
    let down = |reason: String, was_up: bool| {
        let _ = tx.send(Internal::Down { addr: addr.clone(), epoch, reason, was_up });
    };
    let mut link = tokio::select! {
        r = tokio::time::timeout(t.connect_timeout, backend.connect(&addr)) => match r {
            Ok(Ok(l)) => l,
            Ok(Err(e)) => return down(e, false),
            Err(_) => return down("it did not answer in time".into(), false),
        },
        _ = &mut stop => return down("disconnected".into(), false),
    };
    // the vendor wants a `50` straight after connecting; then the raw reports are asked for
    if let Err(e) = link.write(&proto::no_trigger()).await {
        link.close().await;
        return down(format!("the first command failed: {e}"), false);
    }
    tokio::time::sleep(t.after_first_command).await;
    if let Err(e) = link.write(&proto::raw_sensor()).await {
        link.close().await;
        return down(format!("asking for the sensor reports failed: {e}"), false);
    }
    let _ = tx.send(Internal::Up { addr: addr.clone(), epoch });
    let mut last = Instant::now();
    let mut check_at = last + t.silence;
    let mut keepalive = tokio::time::interval_at(tokio::time::Instant::now() + t.keepalive, t.keepalive);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // while Identify's white is showing, the keepalive leaves the lights alone
    let mut flash_until = Instant::now();
    loop {
        tokio::select! {
            _ = keepalive.tick() => {
                // the raw-report command again, and the light colour, so the Pawprint hears two kinds of command from us
                let mut ok = true;
                if let Err(e) = link.write(&proto::raw_sensor()).await {
                    debug!("keepalive to {addr} failed: {e}");
                    ok = false;
                }
                if Instant::now() >= flash_until
                    && let Err(e) = link.write(&proto::lights(proto::RESTING_COLOUR)).await
                {
                    debug!("keepalive colour to {addr} failed: {e}");
                    ok = false;
                }
                let rssi = link.rssi().await;
                let _ = tx.send(Internal::Ping { addr: addr.clone(), epoch, ok, rssi });
            }
            _ = &mut stop => {
                link.close().await;
                return down("disconnected".into(), true);
            }
            w = write_rx.recv() => if let Some(b) = w {
                if b == proto::lights(7) {
                    flash_until = Instant::now() + Duration::from_millis(2500);
                }
                if let Err(e) = link.write(&b).await {
                    debug!("write to {addr} failed: {e}");
                }
            },
            ev = link.next() => match ev {
                LinkEvent::Data(d) => {
                    last = Instant::now();
                    check_at = last + t.silence;
                    let _ = tx.send(Internal::Report { addr: addr.clone(), epoch, report: proto::decode(&d) });
                }
                LinkEvent::Down(why) => return down(why, true),
            },
            _ = tokio::time::sleep_until(check_at.into()) => {
                // quiet for a second: is it still connected? A false report from the system is not enough to give up on, silence is.
                if !link.alive().await {
                    return down("the system says it is no longer connected".into(), true);
                }
                if last.elapsed() >= t.dead {
                    link.close().await;
                    return down(format!("no reports for {} s", t.dead.as_secs()), true);
                }
                // still quiet, still connected: look again after another quiet stretch
                check_at = Instant::now() + t.silence;
            }
        }
    }
}

#[path = "manager_rules.rs"]
mod acting;

#[cfg(test)]
#[path = "manager_tests.rs"]
mod tests;
