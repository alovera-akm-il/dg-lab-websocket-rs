//! Engine tests. A simulated box answers the engine's messages, and time is advanced by hand, so minutes of playback
//! run instantly.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::*;
use crate::{
    hold::{HoldSettings, Side},
    store::Library,
};

const APP: &str = "app1";
const SLOT: &str = "slot-0";

/// A simulated Coyote behind the DG-LAB app.
struct Sim {
    e: Engine,
    out: mpsc::UnboundedReceiver<Value>,
    now: Instant,
    dir: ConfigDir,
    /// What the simulated box reports.
    levels: [u32; 2],
    /// A cap the box applies to its own level (its soft limit).
    soft: [u32; 2],
    /// What the app says the device is.
    kind: &'static str,
    /// Answer level steps at once, but hold back the box's level report until `release_report`.
    hold_reports: bool,
    /// Never answer anything, as if the app had hung.
    silent: bool,
    /// The cap the app reports for each channel (`intensityMax`), if it reports one.
    caps: [Option<u32>; 2],
    /// The battery the app reports.
    battery: u32,
    /// The request id of the latest ping, so a test can answer it late.
    last_ping: Option<String>,
    /// Every request the engine sent, in order: (method, data).
    log: Vec<(String, Value)>,
}

impl Sim {
    fn new() -> Self {
        Self::with(|_| {})
    }

    fn with(f: impl FnOnce(&mut Config)) -> Self {
        let dir = ConfigDir { path: std::env::temp_dir().join(format!("dgl-eng-{}-{}", std::process::id(), rand::random::<u32>())) };
        dir.ensure().unwrap();
        Self::build(dir, f, &Workspace::default())
    }

    fn build(dir: ConfigDir, f: impl FnOnce(&mut Config), ws: &Workspace) -> Self {
        let saved = dir.load_config();
        let mut cfg = saved.clone();
        f(&mut cfg);
        let (library, _) = Library::load(&dir, &cfg.library);
        let (out_tx, out) = mpsc::unbounded_channel();
        let now = Instant::now();
        let pairing = Pairing { ws_base: "ws://192.168.1.133:4000/v4".into(), iface: "wlp0s20f3".into(), ip: "192.168.1.133".into() };
        let (e, _handle, _rx) = Engine::new(cfg, saved, dir.clone(), library, ws, pairing, out_tx, now);
        Sim { e, out, now, dir, levels: [0, 0], soft: [200, 200], kind: "COYOTE_030", hold_reports: false, silent: false, caps: [None, None], battery: 82, last_ping: None, log: Vec::new() }
    }

    fn device(&self) -> Value {
        json!({ "slotId": SLOT, "name": "Coyote 3.0", "type": self.kind,
                "props": { "intensityA": self.levels[0], "intensityB": self.levels[1], "power": self.battery },
                "slotState": { "hasDevice": true, "markLight": "yellow", "channelA": self.channel_state(0), "channelB": self.channel_state(1) } })
    }

    fn channel_state(&self, ch: usize) -> Value {
        match self.caps[ch] {
            Some(cap) => json!({ "intensityMax": cap, "isMuted": false, "warmUpScale": 0, "comfortLimit": { "absoluteMax": cap, "comfortMax": cap / 2, "overheat": false, "overheatPercent": 0 } }),
            None => json!({}),
        }
    }

    fn net(&mut self, ev: NetEvent) {
        self.e.handle(EngineMsg::Net(ev), self.now);
    }

    fn event(&mut self, ev: Value) {
        self.net(NetEvent::Data { client: APP.into(), data: ev });
        self.pump();
    }

    /// The box connects through an app, at these levels.
    fn attach(&mut self, a: u32, b: u32) {
        self.levels = [a, b];
        self.net(NetEvent::Hello("ctrl0001".into()));
        self.net(NetEvent::Attached(APP.into()));
        let dev = self.device();
        self.event(json!({ "t": "ev", "ev": "devices.snapshot", "devices": [dev] }));
    }

    fn patch_levels(&mut self) {
        let (a, b) = (self.levels[0], self.levels[1]);
        self.event(json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": SLOT, "props": { "intensityA": a, "intensityB": b } }] }));
    }

    fn ui(&mut self, cmd: &str, arg: Value) {
        self.e.handle(EngineMsg::Ui(json!({ "cmd": cmd, "arg": arg })), self.now);
        self.pump();
    }

    /// Answers everything the engine has sent, until it stops sending.
    fn pump(&mut self) {
        loop {
            let mut frames = Vec::new();
            while let Ok(f) = self.out.try_recv() {
                frames.push(f);
            }
            if frames.is_empty() {
                return;
            }
            for f in frames {
                let data = f["data"].clone();
                let (m, d, id) = (data["m"].as_str().unwrap_or("").to_string(), data["data"].clone(), data["reqId"].as_str().unwrap_or("").to_string());
                self.log.push((m.clone(), d.clone()));
                if m == "ping" {
                    self.last_ping = Some(id.clone());
                }
                if self.silent {
                    continue;
                }
                match m.as_str() {
                    "ping" => self.net(NetEvent::Data { client: APP.into(), data: json!({ "t": "resp", "reqId": id, "result": 1 }) }),
                    "devices.get" => {
                        let dev = self.device();
                        self.net(NetEvent::Data { client: APP.into(), data: json!({ "t": "resp", "reqId": id, "result": { "devices": [dev] } }) });
                    }
                    "device.op" => {
                        let ch = d["c"].as_u64().unwrap_or(0) as usize;
                        let new = match d["t"].as_u64() {
                            Some(3) => Some((self.levels[ch] as i64 + d["v"].as_i64().unwrap()).clamp(0, self.soft[ch] as i64) as u32),
                            Some(7) => Some(0),
                            _ => None,
                        };
                        if let Some(n) = new {
                            self.levels[ch] = n;
                            self.net(NetEvent::Data { client: APP.into(), data: json!({ "t": "resp", "reqId": id, "result": { "reason": "completed" } }) });
                            if !self.hold_reports {
                                self.patch_levels_quiet();
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// The held-back level report finally arrives.
    fn release_report(&mut self) {
        self.patch_levels_quiet();
        self.pump();
    }

    fn patch_levels_quiet(&mut self) {
        let (a, b) = (self.levels[0], self.levels[1]);
        self.net(NetEvent::Data { client: APP.into(), data: json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": SLOT, "props": { "intensityA": a, "intensityB": b } }] }) });
    }

    /// Advances time in 100 ms ticks.
    fn run(&mut self, ms: u64) {
        for _ in 0..ms / 100 {
            self.now += Duration::from_millis(100);
            self.e.tick(self.now);
            self.pump();
        }
    }

    fn state(&self) -> Value {
        self.e.state_json()["state"].clone()
    }

    fn ops(&self, t: u64, ch: u64) -> Vec<Value> {
        self.log.iter().filter(|(m, d)| m == "device.op" && d["t"] == t && d["c"] == ch).map(|(_, d)| d.clone()).collect()
    }

    fn clears(&self, ch: u64) -> usize {
        self.log.iter().filter(|(m, d)| m == "device.op.clear" && d["c"] == ch).count()
    }

    /// Every pulse frame sent for a channel, in order.
    fn frames(&self, ch: u64) -> Vec<String> {
        self.ops(0, ch).iter().flat_map(|d| d["v"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string())).collect()
    }

    fn add(&mut self, ch: &str, wf: &str, dur: u32, level: i32) {
        self.ui("add", json!({ "ch": ch, "wf": wf, "dur": dur, "level": level }));
    }

    fn pl(&self, ch: &str) -> Value {
        self.state()["playlists"][ch].clone()
    }
}

fn frame(wf: &str, ms: u64) -> String {
    wave::get(wf).unwrap().frame_at(ms).to_string()
}

// ---------- connecting ----------

#[test]
fn connecting_takes_the_boxs_level_as_the_base_without_changing_it() {
    let mut s = Sim::new();
    s.attach(18, 12);
    s.run(1000);
    let st = s.state();
    assert_eq!(st["link"], "ready");
    assert_eq!((st["channels"]["A"]["base"].as_u64(), st["channels"]["B"]["base"].as_u64()), (Some(18), Some(12)));
    assert!(s.ops(3, 0).is_empty() && s.ops(3, 1).is_empty(), "connecting must never move the output");
    assert_eq!(st["device"]["battery"], 82);
}

#[test]
fn the_state_shows_each_channels_circuit_as_the_box_reports_it() {
    let mut s = Sim::new();
    s.attach(0, 0);
    let st = s.state();
    assert_eq!((st["channels"]["A"]["circuit"].clone(), st["channels"]["B"]["circuit"].clone()), (json!(null), json!(null)), "nothing reported yet");
    s.event(json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": SLOT, "props": { "channelAStatus": 2, "channelBStatus": 1 } }] }));
    let st = s.state();
    assert_eq!((st["channels"]["A"]["circuit"].as_u64(), st["channels"]["B"]["circuit"].as_u64()), (Some(2), Some(1)));
    // a later patch that changes only one channel keeps the other
    s.event(json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": SLOT, "props": { "channelBStatus": 3 } }] }));
    let st = s.state();
    assert_eq!((st["channels"]["A"]["circuit"].as_u64(), st["channels"]["B"]["circuit"].as_u64()), (Some(2), Some(3)));
}

#[test]
fn the_circuit_is_not_shown_without_a_box() {
    let mut s = Sim::new();
    s.attach(0, 0);
    s.event(json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": SLOT, "props": { "channelAStatus": 2 } }] }));
    s.event(json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": SLOT, "slotState": { "hasDevice": false } }] }));
    assert_eq!(s.state()["channels"]["A"]["circuit"], json!(null));
}

#[test]
fn the_link_follows_the_app_and_the_box() {
    let mut s = Sim::new();
    assert_eq!(s.state()["link"], "waiting");
    s.net(NetEvent::Hello("ctrl0001".into()));
    s.net(NetEvent::Attached(APP.into()));
    assert_eq!(s.state()["link"], "attached");
    let dev = s.device();
    s.event(json!({ "t": "ev", "ev": "devices.snapshot", "devices": [dev] }));
    assert_eq!(s.state()["link"], "ready");
    s.event(json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": SLOT, "slotState": { "hasDevice": false } }] }));
    assert_eq!(s.state()["link"], "attached");
}

#[test]
fn only_the_devices_we_can_drive_count_as_boxes() {
    let mut s = Sim::new();
    s.kind = "OVC_1"; // an Opossum vibration controller
    s.attach(10, 10);
    assert_eq!(s.state()["link"], "attached", "this program cannot drive an Opossum");
    s.add("A", "TIDE", 30, 0);
    s.ui("play", json!({ "ch": "A" }));
    s.run(2000);
    assert!(s.frames(0).is_empty(), "nothing is ever sent to a device we cannot drive");
}

// ---------- playback ----------

#[test]
fn playing_queues_two_seconds_ahead_and_keeps_pace_without_gaps() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 30, 0);
    s.ui("play", json!({ "ch": "A" }));
    // at once: two seconds in two one-second segments
    let first = s.ops(0, 0);
    assert_eq!(first.len(), 2);
    assert_eq!((first[0]["s"].as_str(), first[0]["c"].as_u64(), first[0]["p"].as_u64(), first[0]["d"].as_u64()), (Some(SLOT), Some(0), Some(1), Some(1000)));
    assert_eq!(first[0]["v"].as_array().unwrap().len(), 10);

    s.run(5000);
    // five seconds played, so seven seconds queued: nothing late and nothing extra
    let frames = s.frames(0);
    assert_eq!(frames.len(), 70);
    // and they are exactly the waveform, in order, looping: no gap and no overlap
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(*f, frame("TIDE", i as u64 * 100), "frame {i}");
    }
    assert!(s.frames(1).is_empty(), "channel B was not started");
}

#[test]
fn a_long_item_loops_its_waveform_and_the_next_item_follows_seamlessly() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "EXTRUSTION", 5, 0); // a 0.2 s loop
    s.add("A", "CLIMB", 5, 0);
    s.ui("play", json!({ "ch": "A" }));
    s.run(8000);
    let frames = s.frames(0);
    assert_eq!(frames.len(), 100); // 8 s played + 2 s ahead
    for i in 0..50 {
        assert_eq!(frames[i], frame("EXTRUSTION", i as u64 * 100), "extrusion frame {i}");
    }
    for i in 50..100 {
        assert_eq!(frames[i], frame("CLIMB", (i as u64 - 50) * 100), "climb frame {i}");
    }
}

#[test]
fn pausing_clears_the_queue_and_resuming_continues_from_the_same_place() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 30, 0);
    s.ui("play", json!({ "ch": "A" }));
    s.run(3000);
    s.ui("pause", json!({ "ch": "A" }));
    assert_eq!(s.clears(0), 1);
    let sent_at_pause = s.frames(0).len();
    s.run(5000);
    assert_eq!(s.frames(0).len(), sent_at_pause, "nothing is sent while paused");
    let pos = s.pl("A")["pos"].as_f64().unwrap();
    assert!((2.9..=3.1).contains(&pos), "position held at about 3 s, was {pos}");

    s.ui("play", json!({ "ch": "A" }));
    let resumed = s.frames(0);
    // frames after the pause start where the play position was, not where the queue had got to
    assert_eq!(resumed[sent_at_pause], frame("TIDE", 3000));
}

#[test]
fn halting_returns_to_the_start() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 30, 0);
    s.add("A", "CLIMB", 30, 0);
    s.ui("play", json!({ "ch": "A" }));
    s.run(2000);
    s.ui("next", json!({ "ch": "A" }));
    assert_eq!(s.pl("A")["index"], 1);
    s.ui("halt", json!({ "ch": "A" }));
    let p = s.pl("A");
    assert_eq!((p["status"].as_str(), p["index"].as_u64(), p["pos"].as_f64()), (Some("stopped"), Some(0), Some(0.0)));
    assert!(s.clears(0) >= 2);
}

#[test]
fn a_once_playlist_stops_when_it_has_played_through() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 5, 0);
    s.add("A", "CLIMB", 5, 0);
    s.ui("mode", json!({ "ch": "A", "mode": "once" }));
    s.ui("play", json!({ "ch": "A" }));
    s.run(9500);
    assert_eq!(s.pl("A")["status"], "playing");
    s.run(1000);
    assert_eq!(s.pl("A")["status"], "stopped");
    assert_eq!(s.frames(0).len(), 100, "exactly ten seconds of frames, no more");
}

#[test]
fn loop_wraps_around_and_shuffle_visits_everything_once_per_pass() {
    let mut s = Sim::new();
    s.attach(10, 10);
    for w in ["TIDE", "CLIMB", "PULSE", "BUBBLE", "DANCE", "RHYTHM"] {
        s.add("B", w, 5, 0);
    }
    s.ui("mode", json!({ "ch": "B", "mode": "shuffle" }));
    s.ui("play", json!({ "ch": "B" }));
    let mut seen = vec![s.pl("B")["index"].as_u64().unwrap()];
    for _ in 0..5 {
        s.run(5000);
        seen.push(s.pl("B")["index"].as_u64().unwrap());
    }
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), 6, "one pass visits every item once, got {seen:?}");
    // the order the page is shown is a permutation, and so is the next pass
    let order: Vec<u64> = s.pl("B")["order"].as_array().unwrap().iter().map(|x| x.as_u64().unwrap()).collect();
    let mut o = order.clone();
    o.sort();
    assert_eq!(o, vec![0, 1, 2, 3, 4, 5]);
}

#[test]
fn a_shuffled_pass_never_starts_with_the_item_that_just_ended() {
    let mut p = Playlist::new();
    p.mode = Mode::Shuffle;
    p.items = (0..4).map(|i| Item { id: format!("i{i}"), wf: "TIDE".into(), dur: 5, level: 0 }).collect();
    for _ in 0..200 {
        let pass = p.make_pass(Some(2));
        assert_ne!(pass[0], 2);
        let mut s = pass.clone();
        s.sort();
        assert_eq!(s, vec![0, 1, 2, 3]);
    }
}

// ---------- levels ----------

#[test]
fn crossing_an_item_boundary_steps_the_level_once() {
    let mut s = Sim::new();
    s.attach(18, 12);
    s.add("A", "TIDE", 5, 6);
    s.add("A", "CLIMB", 5, -4);
    s.ui("play", json!({ "ch": "A" }));
    s.run(300);
    assert_eq!(s.levels[0], 24, "the first item's +6 is applied when it starts");
    s.run(4400);
    assert_eq!(s.ops(3, 0).len(), 1, "no other step inside the first item");
    s.run(1000);
    assert_eq!(s.levels[0], 14, "the whole difference in one step at the boundary");
    let steps: Vec<i64> = s.ops(3, 0).iter().map(|d| d["v"].as_i64().unwrap()).collect();
    assert_eq!(steps, vec![6, -10]);
    assert!(s.ops(3, 1).is_empty(), "channel B untouched");
}

#[test]
fn changing_the_base_level_moves_every_item_with_it() {
    let mut s = Sim::new();
    s.attach(18, 12);
    s.add("A", "TIDE", 30, 6);
    s.ui("play", json!({ "ch": "A" }));
    s.run(500);
    assert_eq!(s.levels[0], 24);
    s.ui("intensity", json!({ "ch": "A", "target": 30 }));
    s.run(500);
    assert_eq!(s.levels[0], 36);
    s.ui("bump", json!({ "ch": "A", "delta": -5 }));
    s.run(500);
    assert_eq!(s.levels[0], 31);
    assert_eq!(s.state()["channels"]["A"]["base"], 25);
}

#[test]
fn the_max_intensity_caps_everything_the_engine_asks_for() {
    let mut s = Sim::with(|c| c.max_intensity = 50);
    s.attach(10, 10);
    s.ui("intensity", json!({ "ch": "A", "target": 500 }));
    s.run(500);
    assert_eq!(s.levels[0], 50);
    s.add("A", "TIDE", 30, 100); // an item far above the cap
    s.ui("play", json!({ "ch": "A" }));
    s.run(500);
    assert_eq!(s.levels[0], 50, "base plus item level is clamped to the max");
    s.ui("bump", json!({ "ch": "B", "delta": 1000 }));
    s.run(500);
    assert_eq!(s.levels[1], 50);
}

#[test]
fn lowering_the_max_lowers_levels_above_it_and_is_saved() {
    let mut s = Sim::new();
    s.attach(180, 20);
    s.run(200);
    s.ui("setCeiling", json!({ "value": 100 }));
    s.run(500);
    assert_eq!(s.levels[0], 100);
    assert_eq!(s.state()["limits"]["ceiling"], 100);
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(s.dir.file("config.json")).unwrap()).unwrap();
    assert_eq!(saved["maxIntensity"], 100);
}

#[test]
fn a_turn_of_the_wheel_on_the_box_is_adopted_not_fought() {
    let mut s = Sim::new();
    s.attach(18, 12);
    s.run(500);
    s.levels[0] = 9; // the person turns the wheel down
    s.patch_levels();
    s.run(2000);
    assert!(s.ops(3, 0).is_empty(), "the engine must not push the level back");
    assert_eq!(s.state()["channels"]["A"]["base"], 9, "the page follows the box");
}

#[test]
fn a_level_the_box_will_not_reach_is_accepted_after_a_few_tries() {
    let mut s = Sim::new();
    s.attach(20, 20);
    s.soft = [30, 200]; // the box's own soft limit on A
    s.run(200);
    s.ui("intensity", json!({ "ch": "A", "target": 100 }));
    s.run(5000);
    assert_eq!(s.levels[0], 30);
    let n = s.ops(3, 0).len();
    assert!((1..=3).contains(&n), "stops pushing after a few steps, sent {n}");
    s.run(5000);
    assert_eq!(s.ops(3, 0).len(), n, "and stays stopped");
    assert_eq!(s.state()["channels"]["A"]["level"], 30, "the page shows what the box really does");
}

// ---------- overrides ----------

fn playing_a(s: &mut Sim) {
    s.attach(18, 12);
    s.add("A", "TIDE", 60, 6);
    s.ui("play", json!({ "ch": "A" }));
    s.run(300);
}

#[test]
fn an_override_adds_to_the_level_with_the_apps_temporary_intensity() {
    let mut s = Sim::new();
    playing_a(&mut s);
    assert_eq!(s.levels[0], 24);
    let before_pos = s.pl("A")["pos"].as_f64().unwrap();
    s.ui("override", json!({ "ch": "A", "delta": 15, "dur": 3, "wf": "SHADE" }));

    // clear the playlist's queue, then the temporary change, then the waveform for the whole duration
    let log: Vec<&(String, Value)> = s.log.iter().rev().take(5).collect();
    let _ = log;
    assert_eq!(s.clears(0), 1);
    let temp = s.ops(4, 0);
    assert_eq!(temp.len(), 1);
    assert_eq!((temp[0]["v"].as_i64(), temp[0]["d"].as_u64()), (Some(15), Some(3000)));
    let shade: Vec<_> = s.ops(0, 0).into_iter().rev().take(1).collect();
    assert_eq!(shade[0]["v"].as_array().unwrap().len(), 30);
    assert_eq!(shade[0]["v"][0], frame("SHADE", 0));
    assert_eq!(s.pl("A")["held"], true);

    s.run(2000);
    assert_eq!(s.ops(3, 0).len(), 1, "no level steps while the app holds the temporary change");
    let held_pos = s.pl("A")["pos"].as_f64().unwrap();
    assert!((held_pos - before_pos).abs() < 0.01, "the playlist is held, not skipped");

    s.run(1500);
    assert_eq!(s.pl("A")["held"], false);
    assert!(s.state()["overrides"]["A"].is_null());
    // the playlist resumes from where it was
    let frames = s.frames(0);
    let last = frames.last().unwrap();
    let _ = last;
    s.run(500);
    assert!(s.pl("A")["pos"].as_f64().unwrap() > held_pos, "and carries on");
}

#[test]
fn an_override_can_remove_and_is_limited_to_what_the_level_can_take() {
    let mut s = Sim::new();
    playing_a(&mut s);
    s.ui("override", json!({ "ch": "A", "delta": -10, "dur": 2, "wf": "SHADE" }));
    assert_eq!(s.ops(4, 0)[0]["v"], -10);
    s.run(2500);

    // at 24 an override of -40 can only remove 24
    s.ui("override", json!({ "ch": "A", "delta": -40, "dur": 2, "wf": "SHADE" }));
    assert_eq!(s.ops(4, 0)[1]["v"], -24);
    s.run(2500);

    // and at the top it can only add what is left under the max
    s.ui("intensity", json!({ "ch": "A", "target": 190 }));
    s.run(500);
    s.ui("override", json!({ "ch": "A", "delta": 50, "dur": 2, "wf": "SHADE" }));
    assert_eq!(s.ops(4, 0)[2]["v"], 4, "190 + 6 from the item is 196; 200 is the most");
}

#[test]
fn step_mode_raises_and_restores_with_level_steps() {
    let mut s = Sim::with(|c| c.override_mode = OverrideMode::Step);
    playing_a(&mut s);
    s.ui("override", json!({ "ch": "A", "delta": 15, "dur": 2, "wf": "SHADE" }));
    assert!(s.ops(4, 0).is_empty(), "no temporary-intensity task in step mode");
    s.run(500);
    assert_eq!(s.levels[0], 39);
    s.run(2500);
    assert_eq!(s.levels[0], 24, "put back to exactly where it was");
}

#[test]
fn a_repeating_override_runs_again_on_schedule_and_then_ends() {
    let mut s = Sim::new();
    playing_a(&mut s);
    s.ui("override", json!({ "ch": "A", "delta": 10, "dur": 2, "wf": "SHADE", "every": 8, "times": 2 }));
    s.run(1000);
    assert_eq!(s.state()["overrides"]["A"]["phase"], "active");
    s.run(2000); // t = 3 s: between runs
    let o = s.state()["overrides"]["A"].clone();
    assert_eq!((o["phase"].as_str(), o["runIndex"].as_u64()), (Some("waiting"), Some(1)));
    assert!((o["nextIn"].as_f64().unwrap() - 5.0).abs() < 0.3);
    assert_eq!(s.ops(4, 0).len(), 1);
    s.run(5200); // t = 8.2 s: the second run has started
    assert_eq!(s.ops(4, 0).len(), 2);
    assert_eq!(s.state()["overrides"]["A"]["runIndex"], 2);
    s.run(2200);
    assert!(s.state()["overrides"]["A"].is_null(), "two runs and it is over");
    s.run(10_000);
    assert_eq!(s.ops(4, 0).len(), 2);
}

#[test]
fn cancelling_an_override_clears_it_and_resumes_the_playlist() {
    let mut s = Sim::new();
    playing_a(&mut s);
    s.ui("override", json!({ "ch": "A", "delta": 15, "dur": 30, "wf": "SHADE" }));
    s.run(1000);
    let clears = s.clears(0);
    s.ui("cancelOverride", json!({ "ch": "A" }));
    assert_eq!(s.clears(0), clears + 1, "the override's frames and temporary change are dropped");
    assert_eq!(s.pl("A")["held"], false);
    let n = s.frames(0).len();
    s.run(1000);
    assert!(s.frames(0).len() > n, "the playlist carries on");
}

#[test]
fn an_override_needs_a_box() {
    let mut s = Sim::new();
    s.ui("override", json!({ "ch": "A", "delta": 15, "dur": 3, "wf": "SHADE" }));
    assert!(s.state()["overrides"]["A"].is_null());
    assert!(s.log.is_empty());
}

// ---------- sessions ----------

#[test]
fn the_session_clock_pauses_only_when_an_override_holds_the_only_thing_playing() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 60, 0);
    s.add("B", "CLIMB", 60, 0);
    s.ui("sessionLength", json!({ "length": 600 }));
    s.ui("sessionStart", json!({}));
    s.run(1000);
    let t0 = s.state()["session"]["elapsed"].as_f64().unwrap();
    assert!((0.9..=1.1).contains(&t0));

    // an override on one channel while the other plays: the clock keeps running
    s.ui("override", json!({ "ch": "A", "delta": 5, "dur": 3, "wf": "SHADE" }));
    s.run(2000);
    assert!((s.state()["session"]["elapsed"].as_f64().unwrap() - 3.0).abs() < 0.2);
    s.run(1500);

    // on both channels: it stands still
    s.ui("override", json!({ "ch": "AB", "delta": 5, "dur": 3, "wf": "SHADE" }));
    let frozen = s.state()["session"]["elapsed"].as_f64().unwrap();
    s.run(2000);
    assert!((s.state()["session"]["elapsed"].as_f64().unwrap() - frozen).abs() < 0.01);
    s.run(1500);
    s.run(1000);
    assert!(s.state()["session"]["elapsed"].as_f64().unwrap() > frozen + 0.5, "and runs again afterwards");

    // an override on A while B is paused: nothing else is playing, so it stands still
    s.ui("pause", json!({ "ch": "B" }));
    let frozen = s.state()["session"]["elapsed"].as_f64().unwrap();
    s.ui("override", json!({ "ch": "A", "delta": 5, "dur": 3, "wf": "SHADE" }));
    s.run(2000);
    assert!((s.state()["session"]["elapsed"].as_f64().unwrap() - frozen).abs() < 0.2);
}

#[test]
fn a_session_stops_everything_when_its_length_is_reached() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 60, 0);
    s.add("B", "CLIMB", 60, 0);
    s.ui("sessionLength", json!({ "length": 10 }));
    s.ui("sessionStart", json!({}));
    s.run(9500);
    assert_eq!(s.state()["session"]["status"], "running");
    s.run(1000);
    let st = s.state();
    assert_eq!(st["session"]["status"], "finished");
    assert_eq!(st["session"]["elapsed"].as_f64().unwrap(), 10.0);
    assert_eq!((st["playlists"]["A"]["status"].as_str(), st["playlists"]["B"]["status"].as_str()), (Some("stopped"), Some("stopped")));
    assert!(s.clears(0) >= 1 && s.clears(1) >= 1, "the box's queues are cleared");
    // base levels are left alone
    assert_eq!(st["channels"]["A"]["base"], 10);
}

#[test]
fn a_session_with_only_once_playlists_ends_when_they_do() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 5, 0);
    s.ui("mode", json!({ "ch": "A", "mode": "once" }));
    s.ui("sessionLength", json!({ "length": 0 }));
    s.ui("sessionStart", json!({}));
    s.run(5600);
    assert_eq!(s.state()["session"]["status"], "finished");
}

#[test]
fn pause_resume_and_stop_act_on_both_channels() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 60, 0);
    s.add("B", "CLIMB", 60, 0);
    s.ui("sessionStart", json!({}));
    s.run(2000);
    s.ui("sessionPause", json!({}));
    let st = s.state();
    assert_eq!((st["playlists"]["A"]["status"].as_str(), st["playlists"]["B"]["status"].as_str()), (Some("paused"), Some("paused")));
    let t = st["session"]["elapsed"].as_f64().unwrap();
    s.run(3000);
    assert_eq!(s.state()["session"]["elapsed"].as_f64().unwrap(), t, "the clock waits too");
    s.ui("sessionStart", json!({}));
    assert_eq!(s.state()["session"]["status"], "running");
    assert_eq!(s.pl("A")["status"], "playing");
    s.ui("sessionStop", json!({}));
    let st = s.state();
    assert_eq!((st["session"]["status"].as_str(), st["session"]["elapsed"].as_f64()), (Some("stopped"), Some(0.0)));
    assert_eq!(st["playlists"]["A"]["pos"].as_f64(), Some(0.0));
}

// ---------- safety ----------

#[test]
fn stop_all_clears_both_channels_sets_them_to_zero_and_cancels_everything() {
    let mut s = Sim::new();
    s.attach(40, 30);
    s.add("A", "TIDE", 60, 5);
    s.add("B", "CLIMB", 60, 5);
    s.ui("sessionStart", json!({}));
    s.run(1000);
    s.ui("override", json!({ "ch": "A", "delta": 10, "dur": 30, "wf": "SHADE" }));
    s.run(500);
    let (ca, cb) = (s.clears(0), s.clears(1));
    s.ui("stopAll", json!({}));
    assert_eq!((s.clears(0), s.clears(1)), (ca + 1, cb + 1));
    assert_eq!(s.ops(7, 0).len(), 1);
    assert_eq!(s.ops(7, 1).len(), 1);
    assert_eq!(s.levels, [0, 0], "the box is at zero");
    let st = s.state();
    assert_eq!(st["session"]["status"], "stopped");
    assert!(st["overrides"]["A"].is_null());
    assert_eq!((st["channels"]["A"]["base"].as_u64(), st["channels"]["B"]["base"].as_u64()), (Some(0), Some(0)));
    assert_eq!(st["playlists"]["A"]["status"], "stopped");
    s.run(3000);
    let n = s.frames(0).len();
    s.run(3000);
    assert_eq!(s.frames(0).len(), n, "nothing more is sent");
}

#[test]
fn losing_the_box_stops_everything_and_sends_nothing_more() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 60, 0);
    s.ui("sessionStart", json!({}));
    s.run(1000);
    s.net(NetEvent::Detached(APP.into()));
    let st = s.state();
    assert_eq!(st["link"], "waiting");
    assert_eq!((st["session"]["status"].as_str(), st["playlists"]["A"]["status"].as_str()), (Some("stopped"), Some("stopped")));
    let n = s.log.len();
    s.run(3000);
    assert_eq!(s.log.len(), n);
}

#[test]
fn nothing_is_sent_without_a_box() {
    let mut s = Sim::new();
    s.add("A", "TIDE", 30, 0);
    s.ui("play", json!({ "ch": "A" }));
    s.ui("sessionStart", json!({}));
    s.ui("intensity", json!({ "ch": "A", "target": 50 }));
    s.run(2000);
    assert!(s.log.is_empty());
    assert_eq!(s.pl("A")["status"], "stopped");
    assert_eq!(s.state()["channels"]["A"]["base"], 0, "the base level only moves with a box to move");
}

#[test]
fn garbage_commands_are_ignored() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.e.handle(EngineMsg::Ui(json!({ "cmd": "launchRockets", "arg": {} })), s.now);
    s.e.handle(EngineMsg::Ui(json!({ "cmd": "add", "arg": { "wf": "NOPE", "dur": 30 } })), s.now);
    s.e.handle(EngineMsg::Ui(json!("hello")), s.now);
    s.add("A", "NOT_A_WAVEFORM", 30, 0);
    assert!(s.pl("A")["items"].as_array().unwrap().is_empty());
}

// ---------- editing, saving, restoring ----------

#[test]
fn editing_while_playing_resends_from_the_play_position() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 30, 0);
    s.add("A", "CLIMB", 30, 0);
    s.ui("play", json!({ "ch": "A" }));
    s.run(4000);
    let clears = s.clears(0);
    let before = s.frames(0).len();
    s.add("A", "PULSE", 30, 0);
    assert_eq!(s.clears(0), clears + 1);
    s.run(1000);
    // still the same item, and the frames that follow the clear start at the play position, 4 s in
    assert_eq!(s.pl("A")["index"], 0);
    assert!(s.frames(0).len() > before);
    assert_eq!(s.frames(0)[before], frame("TIDE", 4000));
}

#[test]
fn removing_the_playing_item_moves_to_the_next() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 30, 0);
    s.add("A", "CLIMB", 30, 0);
    s.ui("play", json!({ "ch": "A" }));
    s.run(2000);
    let id = s.pl("A")["items"][0]["id"].as_str().unwrap().to_string();
    s.ui("remove", json!({ "ch": "A", "id": id }));
    let p = s.pl("A");
    assert_eq!(p["items"].as_array().unwrap().len(), 1);
    assert_eq!((p["index"].as_u64(), p["pos"].as_f64()), (Some(0), Some(0.0)));
    assert_eq!(p["status"], "playing");
}

#[test]
fn loading_never_starts_output_and_saving_tracks_edits() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 30, 4);
    s.add("A", "CLIMB", 20, -2);
    s.ui("mode", json!({ "ch": "A", "mode": "shuffle" }));
    s.ui("save", json!({ "ch": "A", "name": "Warm-up" }));
    assert!(s.dir.file("playlists/warm-up.json").exists());
    let p = s.pl("A");
    assert_eq!((p["name"].as_str(), p["dirty"].as_bool()), (Some("Warm-up"), Some(false)));

    s.add("A", "PULSE", 10, 0);
    assert_eq!(s.pl("A")["dirty"], true, "edited since it was saved");

    s.ui("play", json!({ "ch": "A" }));
    s.run(1000);
    s.ui("load", json!({ "ch": "B", "name": "warm-up" }));
    let b = s.pl("B");
    assert_eq!((b["items"].as_array().unwrap().len(), b["mode"].as_str(), b["status"].as_str()), (2, Some("shuffle"), Some("stopped")));
    assert_eq!(b["items"][0]["level"], 4);
    assert!(s.frames(1).is_empty(), "loading must not play anything");

    s.ui("deleteSaved", json!({ "kind": "playlists", "name": "Warm-up" }));
    assert!(!s.dir.file("playlists/warm-up.json").exists());
    assert!(s.pl("B")["name"].is_null());
}

#[test]
fn sessions_save_the_playlists_the_length_and_the_base_levels() {
    let mut s = Sim::new();
    s.attach(10, 12);
    s.add("A", "TIDE", 60, 3);
    s.add("B", "CLIMB", 30, -1);
    s.ui("mode", json!({ "ch": "B", "mode": "once" }));
    s.ui("sessionLength", json!({ "length": 900 }));
    s.ui("saveSession", json!({ "name": "Tonight" }));
    let file: Value = serde_json::from_str(&std::fs::read_to_string(s.dir.file("sessions/tonight.json")).unwrap()).unwrap();
    assert_eq!(file["length"], 900);
    assert_eq!((file["A"]["base"].as_u64(), file["B"]["base"].as_u64()), (Some(10), Some(12)), "the base level of each channel is kept");
    assert_eq!(s.state()["session"]["dirty"], false);

    s.add("A", "PULSE", 10, 0);
    assert_eq!(s.state()["session"]["dirty"], true);

    s.ui("clear", json!({}));
    s.ui("sessionLength", json!({ "length": 60 }));
    s.ui("loadSession", json!({ "name": "Tonight" }));
    let st = s.state();
    assert_eq!(st["session"]["length"], 900);
    assert_eq!((st["session"]["status"].as_str(), st["session"]["dirty"].as_bool()), (Some("stopped"), Some(false)));
    assert_eq!(st["playlists"]["A"]["items"].as_array().unwrap().len(), 1);
    assert_eq!((st["playlists"]["B"]["mode"].as_str(), st["playlists"]["B"]["items"][0]["level"].as_i64()), (Some("once"), Some(-1)));
}

#[test]
fn loading_a_session_sets_the_base_levels_and_the_box_follows_but_nothing_plays() {
    let mut s = Sim::new();
    s.attach(10, 12);
    s.add("A", "TIDE", 60, 0);
    s.ui("saveSession", json!({ "name": "Warm" }));
    s.ui("intensity", json!({ "ch": "A", "target": 40 }));
    s.ui("intensity", json!({ "ch": "B", "target": 0 }));
    s.run(3000);
    assert_eq!(s.levels, [40, 0]);
    s.ui("loadSession", json!({ "name": "Warm" }));
    let st = s.state();
    assert_eq!((st["channels"]["A"]["base"].as_u64(), st["channels"]["B"]["base"].as_u64()), (Some(10), Some(12)));
    s.run(3000);
    assert_eq!(s.levels, [10, 12], "the box is steered to the loaded levels");
    assert_eq!(s.state()["playlists"]["A"]["status"], "stopped", "loading never starts output");
    assert!(s.frames(0).is_empty());
}

#[test]
fn a_loaded_level_is_held_to_the_channels_cap() {
    let mut s = Sim::new();
    s.attach(90, 10);
    s.add("A", "TIDE", 60, 0);
    s.ui("saveSession", json!({ "name": "Strong" }));
    s.caps = [Some(50), None];
    s.event(json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": SLOT, "slotState": { "channelA": s.channel_state(0) } }] }));
    s.ui("loadSession", json!({ "name": "Strong" }));
    assert_eq!(s.state()["channels"]["A"]["base"], 50, "the app now limits channel A to 50");
    s.run(3000);
    assert!(s.levels[0] <= 50);
}

#[test]
fn a_session_saved_without_levels_leaves_the_levels_alone() {
    let mut s = Sim::new();
    s.attach(10, 12);
    s.add("A", "TIDE", 60, 0);
    s.ui("saveSession", json!({ "name": "Old" }));
    // as a version that did not keep levels wrote it
    let path = s.dir.file("sessions/old.json");
    let mut file: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    file["A"].as_object_mut().unwrap().remove("base");
    file["B"].as_object_mut().unwrap().remove("base");
    std::fs::write(&path, file.to_string()).unwrap();
    let (library, _) = Library::load(&s.dir, &s.e.saved.library);
    s.e.library = library;
    s.ui("intensity", json!({ "ch": "A", "target": 33 }));
    s.ui("loadSession", json!({ "name": "Old" }));
    assert_eq!(s.state()["session"]["levels"], false, "the page is told this session holds no levels");
    assert_eq!(s.state()["channels"]["A"]["base"], 33, "no level in the file, so the level stays");
    assert_eq!(s.state()["session"]["dirty"], false, "and a level it does not have cannot make it edited");
    assert_eq!(s.state()["playlists"]["A"]["items"].as_array().unwrap().len(), 1);
    // saving it again, with the levels now set, keeps them
    s.ui("saveSession", json!({ "name": "Old" }));
    assert_eq!(s.state()["session"]["levels"], true);
    s.ui("intensity", json!({ "ch": "A", "target": 5 }));
    s.ui("loadSession", json!({ "name": "Old" }));
    assert_eq!(s.state()["channels"]["A"]["base"], 33, "and now loading it sets them");
}

#[test]
fn changing_a_level_after_saving_marks_the_session_edited() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 60, 0);
    s.ui("saveSession", json!({ "name": "Tonight" }));
    assert_eq!(s.state()["session"]["dirty"], false);
    s.ui("bump", json!({ "ch": "B", "delta": 5 }));
    assert_eq!(s.state()["session"]["dirty"], true);
    s.ui("bump", json!({ "ch": "B", "delta": -5 }));
    assert_eq!(s.state()["session"]["dirty"], false, "back to what was saved");
}

#[test]
fn a_session_saved_while_the_box_is_not_connected_holds_no_level_for_it() {
    let mut s = Sim::new();
    s.add("A", "TIDE", 60, 0);
    s.ui("saveSession", json!({ "name": "Offline" }));
    let file: Value = serde_json::from_str(&std::fs::read_to_string(s.dir.file("sessions/offline.json")).unwrap()).unwrap();
    assert!(file["A"].get("base").is_none(), "an unconnected box has no level to keep");
}

#[test]
fn the_config_index_lists_every_saved_file_by_name_and_slug() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 60, 0);
    s.ui("save", json!({ "ch": "A", "name": "Warm-up" }));
    s.ui("saveSession", json!({ "name": "Evening routine" }));
    s.ui("saveOverride", json!({ "name": "Quick surge", "ch": "AB", "delta": -10, "dur": 5, "wf": "SHADE" }));
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(s.dir.file("config.json")).unwrap()).unwrap();
    assert_eq!(cfg["library"]["playlists"], json!([{ "name": "Warm-up", "slug": "warm-up" }]));
    assert_eq!(cfg["library"]["sessions"], json!([{ "name": "Evening routine", "slug": "evening-routine" }]));
    assert_eq!(cfg["library"]["overrides"], json!([{ "name": "Quick surge", "slug": "quick-surge" }]));
    assert_eq!(s.state()["saved"]["overrides"][0]["delta"], -10);
}

#[test]
fn preferences_are_saved_in_config_json() {
    let mut s = Sim::new();
    s.ui("setPrefs", json!({ "theme": "dark", "libDur": 120, "ovForm": { "ch": "B", "delta": -7, "dur": 20, "wf": "BUBBLE", "repeat": true, "every": 35, "times": 0 } }));
    s.ui("setPrefs", json!({ "theme": "neon" }));
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(s.dir.file("config.json")).unwrap()).unwrap();
    assert_eq!(cfg["prefs"]["theme"], "dark", "an unknown theme is ignored");
    assert_eq!(cfg["prefs"]["libDur"], 120);
    assert_eq!(cfg["prefs"]["ovForm"]["delta"], -7);
    assert_eq!(s.state()["prefs"]["ovForm"]["wf"], "BUBBLE");
}

#[test]
fn the_workspace_is_restored_stopped_and_never_with_a_level() {
    let mut s = Sim::new();
    s.attach(25, 15);
    s.add("A", "TIDE", 60, 4);
    s.add("B", "CLIMB", 30, 0);
    s.ui("mode", json!({ "ch": "A", "mode": "shuffle" }));
    s.ui("sessionLength", json!({ "length": 1200 }));
    s.ui("sessionStart", json!({}));
    s.run(1000);
    s.e.shutdown();

    let dir = s.dir.clone();
    let ws = crate::store::load_workspace(&dir);
    let r = Sim::build(dir, |_| {}, &ws);
    let st = r.state();
    assert_eq!(st["playlists"]["A"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(st["playlists"]["A"]["mode"], "shuffle");
    assert_eq!(st["playlists"]["A"]["items"][0]["level"], 4);
    assert_eq!(st["session"]["length"], 1200);
    assert_eq!((st["session"]["status"].as_str(), st["playlists"]["A"]["status"].as_str()), (Some("stopped"), Some("stopped")));
    assert_eq!((st["channels"]["A"]["base"].as_u64(), st["link"].as_str()), (Some(0), Some("waiting")));
}

// ---------- what the page is told ----------

#[test]
fn the_state_has_the_shape_the_page_expects() {
    let mut s = Sim::new();
    s.net(NetEvent::Hello("9f3a21c4".into()));
    let st = s.state();
    for key in ["link", "pairing", "app", "device", "limits", "prefs", "channels", "saved", "session", "playlists", "overrides", "config"] {
        assert!(st.get(key).is_some(), "state.{key} is missing");
    }
    assert_eq!(st["pairing"]["url"], "ws://192.168.1.133:4000/v4?tid=9f3a21c4");
    assert!(st["pairing"]["qr"].as_str().unwrap().starts_with("/api/qr.svg?tid=9f3a21c4&v="), "{}", st["pairing"]["qr"]);
    assert_eq!(st["limits"], json!({ "ceiling": 200, "hardware": 200 }));
    let t = s.e.tick_json();
    assert_eq!(t["t"], "tick");
    assert!(t["playlists"]["A"].get("nextOrder").is_some() && t["overrides"].get("B").is_some());
}

#[tokio::test]
async fn the_page_gets_the_latest_state_and_then_every_change() {
    let dir = ConfigDir { path: std::env::temp_dir().join(format!("dgl-pub-{}-{}", std::process::id(), rand::random::<u32>())) };
    dir.ensure().unwrap();
    let cfg = dir.load_config();
    let (library, _) = Library::load(&dir, &cfg.library);
    let (out_tx, _out) = mpsc::unbounded_channel();
    let (mut e, handle, _rx) = Engine::new(cfg.clone(), cfg, dir, library, &Workspace::default(), Pairing::default(), out_tx, Instant::now());
    let mut events = handle.events.subscribe();
    let first: Value = serde_json::from_str(&handle.latest.borrow()).unwrap();
    assert_eq!(first["t"], "state");
    e.handle(EngineMsg::Net(NetEvent::Hello("abc12345".into())), Instant::now());
    let next: Value = serde_json::from_str(&events.recv().await.unwrap()).unwrap();
    assert_eq!(next["state"]["pairing"]["controllerId"], "abc12345");
}

#[test]
fn command_line_settings_are_never_written_back_to_config_json() {
    let mut s = Sim::with(|c| {
        c.port = 4999;
        c.max_intensity = 50;
        c.override_mode = OverrideMode::Step;
    });
    s.ui("setPrefs", json!({ "theme": "dark" })); // anything that makes the engine write the file
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(s.dir.file("config.json")).unwrap()).unwrap();
    assert_eq!(cfg["port"], 4000, "the flag's port is not saved");
    assert_eq!(cfg["maxIntensity"], 200, "nor the flag's max intensity");
    assert_eq!(cfg["overrideMode"], "temp");
    assert_eq!(cfg["prefs"]["theme"], "dark", "but a preference changed in the page is");
    // the max intensity changed in the page is saved, even when a flag was given
    s.ui("setCeiling", json!({ "value": 80 }));
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(s.dir.file("config.json")).unwrap()).unwrap();
    assert_eq!((cfg["maxIntensity"].as_u64(), cfg["port"].as_u64()), (Some(80), Some(4000)));
}

#[test]
fn one_level_change_is_never_sent_twice_while_the_boxs_report_is_late() {
    // The box answers the step at once but its level report arrives late. A second step computed from the old level
    // would overshoot the goal, and the box only stops that at 200, not at our max intensity.
    let mut s = Sim::with(|c| c.max_intensity = 50);
    s.attach(10, 10);
    s.run(200);
    s.hold_reports = true;
    s.ui("intensity", json!({ "ch": "A", "target": 40 }));
    assert_eq!(s.ops(3, 0).iter().map(|d| d["v"].as_i64().unwrap()).collect::<Vec<_>>(), vec![30]);
    s.run(400); // the report is still on its way
    assert_eq!(s.ops(3, 0).len(), 1, "no second step from a level the box has not reported yet");
    s.release_report();
    s.run(2000);
    assert_eq!(s.ops(3, 0).len(), 1, "and none once it has: the goal is reached");
    assert_eq!(s.levels[0], 40);
}

#[test]
fn a_step_the_app_never_answers_is_not_repeated_from_a_stale_level() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.run(200);
    s.silent = true; // the app hangs: no answer and no report
    s.ui("intensity", json!({ "ch": "A", "target": 40 }));
    assert_eq!(s.ops(3, 0).len(), 1);
    s.run(1400);
    assert_eq!(s.ops(3, 0).len(), 1, "still waiting for the answer");
    s.run(5000);
    assert_eq!(s.ops(3, 0).len(), 1, "after the timeout the level is unknown, so nothing more is sent from the old one");
    // the app comes back and says where the box really is: that becomes the truth and the goal is pursued from it
    s.silent = false;
    s.levels[0] = 25;
    s.patch_levels();
    s.run(500);
    assert_eq!(s.ops(3, 0).len(), 2);
    assert_eq!(s.ops(3, 0)[1]["v"], 15, "from the reported 25, not from the stale 10");
    assert_eq!(s.levels[0], 40);
}

#[test]
fn stopping_does_not_send_a_second_level_step() {
    let mut s = Sim::new();
    s.attach(24, 18);
    s.add("A", "TIDE", 60, 0);
    s.ui("play", json!({ "ch": "A" }));
    s.run(500);
    s.ui("stopAll", json!({}));
    s.run(2000);
    assert_eq!(s.levels, [0, 0]);
    assert!(s.ops(3, 0).is_empty() && s.ops(3, 1).is_empty(), "the set-to-zero is enough; no extra steps");
}


// ---------- the app's buttons ----------

fn press(s: &mut Sim, n: u64) {
    s.event(json!({ "t": "ev", "ev": "custom.action", "action": n }));
}

fn last_press(s: &Sim) -> Value {
    s.state()["phone"]["press"].clone()
}

#[test]
fn a_button_with_nothing_assigned_says_so_and_does_nothing() {
    let mut s = Sim::new();
    s.attach(10, 10);
    assert_eq!(s.state()["phone"]["press"], json!(null), "nothing pressed yet");
    press(&mut s, 3);
    let p = last_press(&s);
    assert_eq!((p["seq"].as_u64(), p["button"].as_u64(), p["ok"].as_bool()), (Some(1), Some(3), Some(false)));
    assert!(p["text"].as_str().unwrap().contains("nothing assigned"));
    press(&mut s, 3);
    assert_eq!(last_press(&s)["seq"], 2, "every press is a new event for the page");
    press(&mut s, 12);
    assert_eq!(last_press(&s)["seq"], 2, "there is no button 12");
}

#[test]
fn the_stop_button_stops_everything_even_without_a_box() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 30, 0);
    s.ui("setButton", json!({ "n": 0, "action": { "do": "stop" } }));
    s.ui("intensity", json!({ "ch": "A", "target": 20 }));
    s.ui("play", json!({ "ch": "A" }));
    s.run(1000);
    press(&mut s, 0);
    let st = s.state();
    assert_eq!(st["channels"]["A"]["base"], 0);
    assert_eq!(st["playlists"]["A"]["status"], "stopped");
    assert_eq!(last_press(&s)["ok"], true);
    // with the app gone there is no box, and Stop still goes through
    s.net(NetEvent::Detached(APP.into()));
    press(&mut s, 0);
    assert_eq!(last_press(&s)["ok"], true);
}

#[test]
fn a_level_button_changes_the_base_by_a_small_step_within_the_max() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.ui("setButton", json!({ "n": 1, "action": { "do": "level", "ch": "A", "delta": 50 } }));
    assert_eq!(s.state()["buttons"][1], json!({ "do": "level", "ch": "A", "delta": 5 }), "a step is never more than 5");
    s.ui("setButton", json!({ "n": 2, "action": { "do": "level", "ch": "AB", "delta": -3 } }));
    press(&mut s, 1);
    press(&mut s, 1);
    let st = s.state();
    assert_eq!((st["channels"]["A"]["base"].as_u64(), st["channels"]["B"]["base"].as_u64()), (Some(20), Some(10)));
    press(&mut s, 2);
    let st = s.state();
    assert_eq!((st["channels"]["A"]["base"].as_u64(), st["channels"]["B"]["base"].as_u64()), (Some(17), Some(7)));
    // the server's max still applies
    s.ui("setCeiling", json!({ "value": 18 }));
    press(&mut s, 1);
    press(&mut s, 1);
    assert_eq!(s.state()["channels"]["A"]["base"], 18);
}

#[test]
fn a_level_button_leaves_a_channel_alone_while_an_override_holds_it() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.ui("setButton", json!({ "n": 1, "action": { "do": "level", "ch": "AB", "delta": 4 } }));
    s.ui("override", json!({ "ch": "A", "delta": 5, "dur": 30, "wf": "SHADE" }));
    s.run(500);
    press(&mut s, 1);
    let st = s.state();
    assert_eq!((st["channels"]["A"]["base"].as_u64(), st["channels"]["B"]["base"].as_u64()), (Some(10), Some(14)));
    assert_eq!(last_press(&s)["ok"], true, "channel B did change");
}

#[test]
fn actions_that_need_the_box_say_so_when_there_is_none() {
    let mut s = Sim::new();
    s.net(NetEvent::Hello("ctrl0001".into()));
    s.net(NetEvent::Attached(APP.into()));
    s.silent = true;
    s.ui("setButton", json!({ "n": 4, "action": { "do": "level", "ch": "A", "delta": 2 } }));
    press(&mut s, 4);
    let p = last_press(&s);
    assert_eq!(p["ok"], false);
    assert!(p["text"].as_str().unwrap().contains("no box"));
    assert_eq!(s.state()["channels"]["A"]["base"], 0);
}

#[test]
fn transport_buttons_do_what_the_page_does() {
    let mut s = Sim::new();
    s.attach(0, 0);
    s.add("A", "TIDE", 30, 0);
    s.add("A", "PULSE", 30, 0);
    s.ui("setButton", json!({ "n": 5, "action": { "do": "toggle", "ch": "A" } }));
    s.ui("setButton", json!({ "n": 6, "action": { "do": "next", "ch": "A" } }));
    s.ui("setButton", json!({ "n": 7, "action": { "do": "prev", "ch": "A" } }));
    press(&mut s, 5);
    assert_eq!(s.pl("A")["status"], "playing");
    s.run(1000);
    press(&mut s, 6);
    assert_eq!(s.pl("A")["index"], 1);
    press(&mut s, 7);
    s.run(100);
    assert_eq!(s.pl("A")["index"], 0);
    press(&mut s, 5);
    assert_eq!(s.pl("A")["status"], "paused");
    press(&mut s, 5);
    assert_eq!(s.pl("A")["status"], "playing", "the same button resumes");
}

#[test]
fn an_override_button_runs_the_saved_preset_and_says_so_when_it_is_gone() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.ui("saveOverride", json!({ "name": "Quick surge", "ch": "A", "delta": 6, "dur": 5, "wf": "SHADE" }));
    s.ui("setButton", json!({ "n": 8, "action": { "do": "override", "preset": "quick SURGE" } }));
    press(&mut s, 8);
    assert!(!s.state()["overrides"]["A"].is_null());
    assert_eq!(last_press(&s)["ok"], true);
    s.ui("cancelOverride", json!({}));
    s.ui("deleteSaved", json!({ "kind": "overrides", "name": "Quick surge" }));
    press(&mut s, 8);
    assert!(s.state()["overrides"]["A"].is_null());
    assert_eq!(last_press(&s)["ok"], false);
}

#[test]
fn the_session_buttons_start_pause_and_stop_it() {
    let mut s = Sim::new();
    s.attach(0, 0);
    s.add("A", "TIDE", 60, 0);
    s.ui("setButton", json!({ "n": 1, "action": { "do": "sessionToggle" } }));
    s.ui("setButton", json!({ "n": 2, "action": { "do": "sessionStop" } }));
    press(&mut s, 1);
    assert_eq!(s.state()["session"]["status"], "running");
    press(&mut s, 1);
    assert_eq!(s.state()["session"]["status"], "paused");
    press(&mut s, 2);
    assert_eq!(s.state()["session"]["status"], "stopped");
}

#[test]
fn the_buttons_are_saved_in_config_json_and_clearing_one_clears_it() {
    let mut s = Sim::new();
    s.ui("setButton", json!({ "n": 9, "action": { "do": "level", "ch": "B", "delta": -2 } }));
    s.ui("setButton", json!({ "n": 0, "action": { "do": "stop" } }));
    let saved = s.dir.load_config();
    assert_eq!(saved.buttons.len(), 10);
    assert_eq!(saved.buttons[0], Some(ButtonAction::Stop));
    assert_eq!(saved.buttons[9], Some(ButtonAction::Level { ch: ChSel::B, delta: -2 }));
    s.ui("setButton", json!({ "n": 0, "action": null }));
    s.ui("setButton", json!({ "n": 10, "action": { "do": "stop" } }));
    let saved = s.dir.load_config();
    assert_eq!(saved.buttons[0], None);
    assert_eq!(saved.buttons.len(), 10, "there is no tenth button after the ninth");
}

// ---------- pinging the app ----------

#[test]
fn the_app_is_pinged_and_the_round_trip_is_shown() {
    let mut s = Sim::new();
    s.silent = true;
    s.attach(0, 0);
    assert_eq!(s.state()["app"]["ping"]["ms"], json!(null), "no reply yet");
    s.run(3000);
    assert!(s.log.iter().any(|(m, _)| m == "ping"), "a ping goes out");
    s.now += Duration::from_millis(40);
    let id = s.last_ping.clone().unwrap();
    s.net(NetEvent::Data { client: APP.into(), data: json!({ "t": "resp", "reqId": id, "result": 5 }) });
    s.pump();
    let ping = s.state()["app"]["ping"].clone();
    assert_eq!((ping["ms"].as_u64(), ping["avg"].as_u64(), ping["max"].as_u64()), (Some(40), Some(40), Some(40)));
    assert_eq!(ping["silent"], json!(null));
}

#[test]
fn an_app_that_stops_answering_is_shown_as_not_responding_until_it_does() {
    let mut s = Sim::new();
    s.attach(0, 0);
    s.run(1000);
    assert_eq!(s.state()["app"]["ping"]["silent"], json!(null));
    s.silent = true;
    s.run(9000);
    let silent = s.state()["app"]["ping"]["silent"].as_u64().expect("shown as silent");
    assert!(silent >= 6, "silent for {silent} s");
    // it comes back
    let id = s.last_ping.clone().unwrap();
    s.net(NetEvent::Data { client: APP.into(), data: json!({ "t": "resp", "reqId": id, "result": 5 }) });
    s.pump();
    assert_eq!(s.state()["app"]["ping"]["silent"], json!(null));
}

#[test]
fn pings_stop_and_the_record_is_cleared_when_the_app_goes() {
    let mut s = Sim::new();
    s.attach(0, 0);
    s.run(4000);
    assert!(!s.state()["app"]["ping"]["ms"].is_null());
    s.net(NetEvent::Detached(APP.into()));
    s.pump();
    let n = s.log.iter().filter(|(m, _)| m == "ping").count();
    s.run(10000);
    assert_eq!(s.log.iter().filter(|(m, _)| m == "ping").count(), n, "nobody to ping");
    assert_eq!(s.state()["app"]["ping"]["ms"], json!(null));
    assert_eq!(s.state()["app"]["ping"]["silent"], json!(null));
}

#[test]
fn pings_do_not_disturb_playback() {
    let mut s = Sim::new();
    s.attach(10, 10);
    s.add("A", "TIDE", 60, 0);
    s.ui("play", json!({ "ch": "A" }));
    s.run(20000);
    assert_eq!(s.state()["playlists"]["A"]["status"], "playing");
    assert!(s.log.iter().filter(|(m, _)| m == "ping").count() >= 5);
}


// ---------- the limits the app reports ----------

#[test]
fn a_channel_is_never_asked_for_more_than_the_app_allows_it() {
    let mut s = Sim::new();
    s.caps = [Some(100), None];
    s.attach(10, 10);
    s.ui("intensity", json!({ "ch": "A", "target": 150 }));
    s.ui("intensity", json!({ "ch": "B", "target": 150 }));
    s.run(3000);
    let st = s.state();
    assert_eq!((st["channels"]["A"]["base"].as_u64(), st["channels"]["B"]["base"].as_u64()), (Some(100), Some(150)));
    assert_eq!((st["channels"]["A"]["cap"].as_u64(), st["channels"]["B"]["cap"].as_u64()), (Some(100), Some(200)));
    assert_eq!(s.levels, [100, 150], "the box was taken to the cap and no further");
    s.ui("bump", json!({ "ch": "A", "delta": 5 }));
    assert_eq!(s.state()["channels"]["A"]["base"], 100);
}

#[test]
fn the_server_max_still_applies_when_it_is_lower_than_the_apps() {
    let mut s = Sim::new();
    s.caps = [Some(100), Some(100)];
    s.attach(10, 10);
    s.ui("setCeiling", json!({ "value": 60 }));
    s.ui("intensity", json!({ "ch": "A", "target": 90 }));
    assert_eq!(s.state()["channels"]["A"]["base"], 60);
    assert_eq!(s.state()["channels"]["A"]["cap"], 60);
}

#[test]
fn items_and_overrides_are_kept_within_the_apps_cap() {
    let mut s = Sim::new();
    s.caps = [Some(100), None];
    s.attach(90, 90);
    s.add("A", "TIDE", 30, 20);
    s.ui("play", json!({ "ch": "A" }));
    s.run(3000);
    assert_eq!(s.levels[0], 100, "90 plus 20 stops at the cap");
    s.ui("setButton", json!({ "n": 0, "action": null }));
    s.ui("override", json!({ "ch": "A", "delta": 30, "dur": 5, "wf": "SHADE" }));
    s.run(1000);
    assert!(s.levels[0] <= 100, "an override cannot go over the cap, it is at {}", s.levels[0]);
}

#[test]
fn a_cap_that_comes_down_takes_the_base_with_it() {
    let mut s = Sim::new();
    s.caps = [Some(200), None];
    s.attach(80, 10);
    s.run(500);
    assert_eq!(s.state()["channels"]["A"]["base"], 80);
    s.event(json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": SLOT, "slotState": { "channelA": { "intensityMax": 50 } } }] }));
    s.run(1000);
    assert_eq!(s.state()["channels"]["A"]["base"], 50);
    assert_eq!(s.state()["channels"]["A"]["cap"], 50);
}

#[test]
fn a_cap_of_zero_or_none_is_taken_as_not_reported() {
    let mut s = Sim::new();
    s.caps = [Some(0), None];
    s.attach(10, 10);
    s.ui("intensity", json!({ "ch": "A", "target": 120 }));
    let st = s.state();
    assert_eq!(st["channels"]["A"]["base"], 120);
    assert_eq!(st["channels"]["A"]["cap"], 200);
    assert_eq!(st["channels"]["B"]["limit"]["cap"], json!(null), "nothing reported for B");
}

#[test]
fn the_state_carries_what_the_app_says_about_each_channel() {
    let mut s = Sim::new();
    s.caps = [Some(100), None];
    s.attach(10, 10);
    s.event(json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": SLOT, "slotState": { "channelA": { "isMuted": true, "warmUpScale": 0.5, "comfortLimit": { "overheat": true, "overheatPercent": 60 } } } }] }));
    let l = s.state()["channels"]["A"]["limit"].clone();
    assert_eq!((l["cap"].as_u64(), l["absolute"].as_u64(), l["comfort"].as_u64()), (Some(100), Some(100), Some(50)));
    assert_eq!((l["muted"].as_bool(), l["overheat"].as_bool(), l["overheatPercent"].as_u64()), (Some(true), Some(true), Some(60)));
    assert_eq!(l["warmUp"], 0.5);
    assert_eq!(s.state()["channels"]["B"]["limit"], json!(null));
}

#[test]
fn a_battery_of_zero_is_not_a_reading() {
    let mut s = Sim::new();
    s.battery = 0;
    s.attach(0, 0);
    assert_eq!(s.state()["device"]["battery"], json!(null));
    s.event(json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": SLOT, "props": { "power": 64 } }] }));
    assert_eq!(s.state()["device"]["battery"], 64);
}

#[test]
fn what_the_app_sends_that_nothing_uses_is_written_to_the_log_once_not_lost() {
    let mut s = Sim::new();
    s.attach(10, 10);
    let base = s.e.seen.len();
    for _ in 0..3 {
        s.event(json!({ "t": "ev", "ev": "accessory.press", "slotId": "paw-1", "button": 1 }));
    }
    assert_eq!(s.e.seen.len(), base + 1, "an event this program does not know is noted once, however often it comes");
    s.event(json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": "paw-1", "props": { "power": 77 } }] }));
    s.event(json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": "paw-1", "props": { "power": 76 } }] }));
    assert_eq!(s.e.seen.len(), base + 2, "and so is an update for a device that was never announced");
    s.net(NetEvent::Data { client: APP.into(), data: json!({ "t": "mystery" }) });
    assert_eq!(s.e.seen.len(), base + 3);
    assert_eq!(s.state()["link"], "ready", "none of it disturbs the box");
}


// ---------- Backoff, Defer and Cooldown ----------

/// Base 40 on A and 30 on B, and on each a 200 s item at +50 followed by a 200 s item at +30, playing.
fn holding_rig() -> Sim {
    let mut s = Sim::new();
    s.attach(40, 30);
    for ch in ["A", "B"] {
        s.add(ch, "TIDE", 200, 50);
        s.add(ch, "PULSE", 200, 30);
    }
    s.ui("play", json!({}));
    s.run(1000);
    assert_eq!(s.levels, [90, 80]);
    s
}

fn press_hold(s: &mut Sim, kind: &str) {
    s.ui("holdPress", json!({ "kind": kind }));
}

fn hold_of(s: &Sim, ch: &str) -> Value {
    s.state()["channels"][ch]["hold"].clone()
}

#[test]
fn backoff_is_off_at_once_for_a_minute_then_at_base_until_the_item_ends() {
    let mut s = holding_rig();
    press_hold(&mut s, "backoff");
    assert_eq!(s.levels, [0, 0], "off the moment it is pressed");
    assert_eq!((s.ops(7, 0).len(), s.ops(7, 1).len()), (1, 1), "set to 0 outright");
    s.run(59_000);
    assert_eq!(s.levels, [0, 0]);
    s.run(2000);
    assert_eq!(s.levels, [40, 30], "straight to base, with no climb");
    assert!(hold_of(&s, "A").is_null());
    assert_eq!(s.state()["channels"]["A"]["atBase"], true);
    s.run(130_000);
    assert_eq!(s.levels, [40, 30], "and it stays there for the rest of the item");
    s.run(10_000);
    assert_eq!(s.levels, [70, 60], "the next item plays at its own level");
    assert_eq!(s.state()["channels"]["A"]["atBase"], false);
    assert_eq!(s.pl("A")["status"], "playing", "the playlist never stopped");
}

#[test]
fn backoff_ends_with_its_item_but_is_always_off_for_ten_seconds() {
    let mut s = holding_rig();
    s.run(194_000); // 5 s of the item left
    press_hold(&mut s, "backoff");
    s.run(8000);
    assert_eq!(s.levels, [0, 0], "the item has ended, but ten seconds have not passed");
    s.run(2500);
    assert_eq!(s.levels, [70, 60], "straight to the next item");

    let mut s = holding_rig();
    s.run(159_000); // 40 s left, so the item ends during the lockout, well past the minimum
    press_hold(&mut s, "backoff");
    s.run(39_000);
    assert_eq!(s.levels, [0, 0]);
    s.run(1500);
    assert_eq!(s.levels, [70, 60], "released as the item ends");
}

#[test]
fn defer_drops_below_where_the_channel_is_at_once_and_climbs_back_along_an_s_curve() {
    let mut s = holding_rig();
    press_hold(&mut s, "defer");
    assert_eq!(s.levels, [70, 60], "20 below where each channel was, not below its base");
    assert_eq!(hold_of(&s, "A")["kind"], "defer");
    s.run(59_000);
    assert_eq!(s.levels, [70, 60]);
    s.run(1000 + 3000);
    assert!((70..73).contains(&s.levels[0]), "slow at first: {}", s.levels[0]);
    s.run(12_000);
    assert!(s.levels[0].abs_diff(80) <= 1, "half way at 15 s: {}", s.levels[0]);
    s.run(16_000);
    assert_eq!(s.levels, [90, 80]);
    assert!(hold_of(&s, "A").is_null());
}

#[test]
fn defer_can_go_above_and_never_below_zero() {
    let mut s = holding_rig();
    s.ui("setHolds", json!({ "dir": "above", "amount": 15 }));
    press_hold(&mut s, "defer");
    assert_eq!(s.levels, [105, 95]);

    let mut s = holding_rig();
    s.ui("setHolds", json!({ "amount": 50 }));
    s.ui("bump", json!({ "ch": "A", "delta": -40 }));
    press_hold(&mut s, "defer");
    assert_eq!(s.levels, [0, 30], "A was at 50 and B at 80");
}

#[test]
fn cooldown_holds_at_base_then_climbs_back() {
    let mut s = holding_rig();
    press_hold(&mut s, "cooldown");
    assert_eq!(s.levels, [40, 30]);
    s.run(89_000);
    assert_eq!(s.levels, [40, 30]);
    s.run(16_000);
    assert!(s.levels[0].abs_diff(65) <= 2, "{}", s.levels[0]);
    s.run(16_000);
    assert_eq!(s.levels, [90, 80]);
}

#[test]
fn cooldown_never_raises_a_channel_that_is_below_base() {
    let mut s = Sim::new();
    s.attach(40, 30);
    s.add("A", "TIDE", 300, -25);
    s.ui("play", json!({}));
    s.run(1000);
    assert_eq!(s.levels[0], 15);
    press_hold(&mut s, "cooldown");
    assert_eq!(s.levels[0], 15);
    s.run(125_000);
    assert_eq!(s.levels[0], 15);
}

#[test]
fn an_item_that_ends_releases_a_defer_or_cooldown_straight_to_the_next_level() {
    for kind in ["defer", "cooldown"] {
        let mut s = holding_rig();
        s.run(169_000); // 30 s of the item left
        press_hold(&mut s, kind);
        s.run(29_000);
        assert!(!hold_of(&s, "A").is_null(), "{kind}");
        s.run(1500);
        assert_eq!(s.levels, [70, 60], "{kind}");
        assert!(hold_of(&s, "A").is_null() && hold_of(&s, "B").is_null(), "{kind}");
    }
}

#[test]
fn each_channel_is_released_when_its_own_item_ends() {
    let mut s = holding_rig();
    press_hold(&mut s, "cooldown");
    s.ui("next", json!({ "ch": "A" }));
    assert_eq!(s.levels, [70, 30], "A skipped to its next item, B is still held");
    assert!(hold_of(&s, "A").is_null() && !hold_of(&s, "B").is_null());
}

#[test]
fn skipping_or_going_back_counts_as_the_item_ending() {
    for (cmd, arg) in [("next", json!({ "ch": "A" })), ("prev", json!({ "ch": "A" })), ("jump", json!({ "ch": "A", "index": 1 }))] {
        let mut s = holding_rig();
        press_hold(&mut s, "defer");
        s.ui(cmd, arg);
        assert!(hold_of(&s, "A").is_null(), "{cmd}");
    }
    // editing the list around the item that is playing does not end it
    let mut s = holding_rig();
    press_hold(&mut s, "defer");
    s.add("A", "PULSE", 30, 0);
    s.ui("mode", json!({ "ch": "A", "mode": "shuffle" }));
    assert!(!hold_of(&s, "A").is_null());
    assert_eq!(s.levels[0], 70);
}

#[test]
fn a_change_to_the_settings_applies_to_a_hold_that_is_running() {
    let mut s = holding_rig();
    press_hold(&mut s, "defer");
    s.ui("setHolds", json!({ "amount": 5 }));
    assert_eq!(s.levels, [85, 75]);
    s.run(20_000);
    s.ui("setHolds", json!({ "dur": 10 }));
    s.run(200);
    assert_eq!(hold_of(&s, "A")["phase"], "ramp", "its new time is over, so it climbs rather than jumping");
    assert!(s.levels[0] < 87, "{}", s.levels[0]);
    s.run(30_000);
    assert_eq!(s.levels[0], 90);
}

#[test]
fn a_shorter_cooldown_chosen_part_way_starts_the_climb_from_the_beginning() {
    let mut s = holding_rig();
    s.ui("setHolds", json!({ "cool": 180 }));
    press_hold(&mut s, "cooldown");
    s.run(125_000);
    s.ui("setHolds", json!({ "cool": 90 }));
    s.run(1000);
    assert_eq!(hold_of(&s, "A")["phase"], "ramp");
    assert!(s.levels[0] < 45, "no jump: {}", s.levels[0]);
}

#[test]
fn backoff_outranks_cooldown_which_outranks_defer() {
    let mut s = holding_rig();
    press_hold(&mut s, "cooldown");
    press_hold(&mut s, "defer");
    assert_eq!(hold_of(&s, "A")["kind"], "cooldown");
    press_hold(&mut s, "backoff");
    assert_eq!((hold_of(&s, "A")["kind"].clone(), s.levels), (json!("backoff"), [0, 0]));
    press_hold(&mut s, "cooldown");
    press_hold(&mut s, "defer");
    assert_eq!(hold_of(&s, "A")["kind"], "backoff");
    s.run(30_000);
    press_hold(&mut s, "backoff");
    s.run(45_000);
    assert_eq!(s.levels, [0, 0], "pressing it again starts its minute again");
}

#[test]
fn stop_ends_everything_but_a_backoff_which_keeps_counting() {
    for (stop, arg) in [("stopAll", json!({})), ("sessionStop", json!({})), ("halt", json!({}))] {
        let mut s = holding_rig();
        press_hold(&mut s, "backoff");
        s.ui(stop, arg);
        assert_eq!(hold_of(&s, "A")["free"], true, "{stop}");
        s.run(20_000);
        s.ui("bump", json!({ "ch": "A", "delta": 5 }));
        s.ui("play", json!({ "ch": "A" }));
        s.ui("next", json!({ "ch": "A" }));
        s.run(5000);
        assert_eq!(s.levels[0], 0, "{stop}: nothing raises it, and no item cuts it short");
        s.run(36_000);
        assert!(hold_of(&s, "A").is_null(), "{stop}");
        assert_eq!(s.state()["channels"]["A"]["atBase"], true, "{stop}: what was started since ends the lockout at base too");
        // Stop all set the base to 0; stopping the session or a channel leaves it
        assert_eq!(s.levels[0], if stop == "stopAll" { 0 } else { 40 }, "{stop}");
    }
    for kind in ["defer", "cooldown"] {
        let mut s = holding_rig();
        press_hold(&mut s, kind);
        s.ui("stopAll", json!({}));
        assert!(hold_of(&s, "A").is_null(), "{kind}");
        assert_eq!(s.levels, [0, 0], "{kind}");
    }
}

#[test]
fn a_session_that_reaches_its_length_ends_the_holds() {
    let mut s = holding_rig();
    s.ui("halt", json!({}));
    s.ui("sessionLength", json!({ "length": 60 }));
    s.ui("sessionStart", json!({}));
    s.run(50_000);
    press_hold(&mut s, "defer");
    s.run(11_000);
    assert!(hold_of(&s, "A").is_null());
    assert_eq!(s.state()["session"]["status"], "finished");
}

#[test]
fn ending_early_climbs_back_from_a_defer_or_cooldown() {
    for (kind, held) in [("defer", 70), ("cooldown", 40)] {
        let mut s = holding_rig();
        press_hold(&mut s, kind);
        s.run(5000);
        s.ui("holdEnd", json!({}));
        assert_eq!(hold_of(&s, "A")["phase"], "ramp", "{kind}");
        assert_eq!(s.levels[0], held, "{kind}: it climbs, it does not jump");
        assert_eq!(hold_of(&s, "A")["canEnd"], false, "{kind}");
        s.run(31_000);
        assert_eq!(s.levels, [90, 80], "{kind}");
    }
}

#[test]
fn a_backoff_can_be_ended_early_only_after_ten_seconds_and_goes_to_base() {
    let mut s = holding_rig();
    press_hold(&mut s, "backoff");
    s.run(9000);
    assert_eq!(hold_of(&s, "A")["canEnd"], false);
    s.ui("holdEnd", json!({}));
    assert_eq!(s.levels, [0, 0]);
    s.run(1500);
    assert_eq!(hold_of(&s, "A")["canEnd"], true);
    s.ui("holdEnd", json!({}));
    assert_eq!(s.levels, [40, 30]);
    assert_eq!(s.state()["channels"]["A"]["atBase"], true);
    s.run(100_000);
    assert_eq!(s.levels, [40, 30]);
}

#[test]
fn nothing_raises_a_held_channel_but_the_base_can_still_come_down() {
    let mut s = holding_rig();
    press_hold(&mut s, "cooldown");
    s.ui("bump", json!({ "ch": "A", "delta": 5 }));
    assert_eq!(s.state()["notice"]["text"], "Channel A is held by Cooldown, so nothing can raise it yet.");
    s.ui("intensity", json!({ "ch": "A", "target": 100 }));
    s.ui("override", json!({ "ch": "AB", "delta": 30, "dur": 5, "wf": "SHADE" }));
    s.run(1000);
    assert_eq!(s.levels, [40, 30]);
    assert!(s.state()["overrides"]["A"].is_null());
    s.ui("bump", json!({ "ch": "A", "delta": -5 }));
    assert_eq!(s.levels[0], 35);
    assert_eq!(s.state()["channels"]["A"]["base"], 35);
}

#[test]
fn pressing_a_hold_cancels_a_running_override() {
    let mut s = holding_rig();
    s.ui("override", json!({ "ch": "AB", "delta": 30, "dur": 20, "wf": "SHADE", "every": 40 }));
    press_hold(&mut s, "backoff");
    assert!(s.state()["overrides"]["A"].is_null());
    s.run(45_000);
    assert_eq!(s.levels, [0, 0], "and it does not come back");
}

#[test]
fn a_box_turned_up_during_a_hold_is_brought_back_and_turned_down_stays_down() {
    let mut s = holding_rig();
    press_hold(&mut s, "cooldown");
    s.run(2000);
    s.levels[0] = 70;
    s.patch_levels();
    s.run(2000);
    assert_eq!(s.levels[0], 40);
    assert_eq!(s.state()["channels"]["A"]["base"], 40);
    s.levels[0] = 25;
    s.patch_levels();
    s.run(2000);
    assert_eq!(s.levels[0], 25);
    assert_eq!(s.state()["channels"]["A"]["base"], 25);
}

#[test]
fn a_hold_counts_on_while_the_playlist_is_paused() {
    let mut s = holding_rig();
    press_hold(&mut s, "defer");
    s.ui("pause", json!({}));
    s.run(61_000);
    assert_eq!(hold_of(&s, "A")["phase"], "ramp");
    s.run(30_000);
    assert!(hold_of(&s, "A").is_null());
    assert_eq!(s.levels, [40, 30], "a paused channel is at base");
}

#[test]
fn a_hold_needs_a_box_and_a_backoff_outlasts_losing_it() {
    let mut s = Sim::new();
    press_hold(&mut s, "backoff");
    assert!(hold_of(&s, "A").is_null());

    let mut s = holding_rig();
    press_hold(&mut s, "backoff");
    s.run(5000);
    s.event(json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": SLOT, "slotState": { "hasDevice": false } }] }));
    s.run(5000);
    s.levels = [50, 50]; // it comes back at some level of its own
    let dev = s.device();
    s.event(json!({ "t": "ev", "ev": "devices.snapshot", "devices": [dev] }));
    s.run(2000);
    assert_eq!(s.levels, [0, 0], "still off when the box returns");
    s.run(50_000);
    assert!(hold_of(&s, "A").is_null());
    assert_eq!(s.levels, [50, 50]);
}

#[test]
fn hold_settings_are_saved_in_config_and_with_a_session() {
    let mut s = holding_rig();
    let st = s.state()["holdSettings"].clone();
    assert_eq!(st, json!({ "dir": "below", "amount": 20, "dur": 60, "cool": 90 }), "the defaults");
    s.ui("setHolds", json!({ "dir": "above", "amount": 10, "dur": 45, "cool": 120 }));
    s.ui("saveSession", json!({ "name": "Evening" }));
    assert_eq!(s.dir.load_config().holds, HoldSettings { dir: Side::Above, amount: 10, dur: 45, cool: 120 });
    assert_eq!(s.state()["session"]["dirty"], false);
    s.ui("setHolds", json!({ "amount": 500, "dur": 0, "cool": 100 }));
    assert_eq!(s.state()["holdSettings"], json!({ "dir": "above", "amount": 50, "dur": 1, "cool": 90 }), "held to their ranges");
    assert_eq!(s.state()["session"]["dirty"], true);
    s.ui("loadSession", json!({ "name": "Evening" }));
    assert_eq!(s.state()["holdSettings"], json!({ "dir": "above", "amount": 10, "dur": 45, "cool": 120 }));
    assert_eq!(s.state()["session"]["dirty"], false);
}

#[test]
fn the_tick_carries_the_holds_while_nothing_else_is_happening() {
    let mut s = holding_rig();
    press_hold(&mut s, "backoff");
    s.ui("stopAll", json!({}));
    s.run(3000);
    let tick = s.e.tick_json();
    assert_eq!(tick["holds"]["A"]["kind"], "backoff");
    assert!((3.0..3.5).contains(&tick["holds"]["A"]["elapsed"].as_f64().unwrap()));
    assert!(s.e.busy());
    s.run(58_000);
    assert!(!s.e.busy());
}

#[test]
fn the_server_says_how_long_a_hold_has_left_and_what_comes_next() {
    let told = |s: &Sim| {
        let h = hold_of(s, "A");
        (h["left"].as_f64().unwrap(), h["then"].as_str().unwrap().to_string())
    };
    let mut s = holding_rig(); // 1 s into a 200 s item
    press_hold(&mut s, "backoff");
    s.run(4000);
    assert_eq!(told(&s), (56.0, "base".into()));
    assert_eq!(hold_of(&s, "A")["endIn"].as_f64(), Some(6.0));

    let mut s = holding_rig();
    s.run(194_000); // 5 s of the item left: the ten second minimum decides
    press_hold(&mut s, "backoff");
    assert_eq!(told(&s), (10.0, "next".into()));
    s.run(7000);
    assert_eq!(told(&s), (3.0, "next".into()));

    let mut s = holding_rig();
    press_hold(&mut s, "defer");
    assert_eq!(told(&s), (60.0, "climb".into()));
    assert_eq!(hold_of(&s, "A")["to"], 90);
    s.run(70_000);
    assert_eq!(told(&s), (20.0, "level".into()));

    let mut s = holding_rig();
    s.run(149_000); // 50 s of the item left, less than a cooldown
    press_hold(&mut s, "cooldown");
    assert_eq!(told(&s), (50.0, "next".into()));
    // paused, the item is going nowhere, so only the cooldown's own time counts
    s.ui("pause", json!({}));
    assert_eq!(told(&s), (90.0, "climb".into()));
}

#[test]
fn defer_never_raises_a_channel_that_is_below_base() {
    for (level, found, held) in [(-25, 15, 0), (-5, 35, 15), (-130, 0, 0)] {
        let mut s = Sim::new();
        s.attach(40, 30);
        s.add("A", "TIDE", 300, level);
        s.ui("play", json!({}));
        s.run(1000);
        assert_eq!(s.levels[0], found);
        press_hold(&mut s, "defer");
        assert_eq!(s.levels[0], held, "item at {level}");
    }
}

#[test]
fn pressing_defer_again_starts_its_time_again_without_stepping_further() {
    for (dir, held) in [("below", 70), ("above", 110)] {
        let mut s = holding_rig();
        s.ui("setHolds", json!({ "dir": dir }));
        for _ in 0..4 {
            press_hold(&mut s, "defer");
            s.run(20_000);
            assert_eq!(s.levels[0], held, "{dir}");
        }
        assert_eq!(s.state()["channels"]["A"]["deferTo"], held, "{dir}: what the page is told another press would do");
    }
}

#[test]
fn a_defer_pressed_on_the_way_back_offsets_from_where_the_channel_is_but_no_higher_than_before() {
    let mut s = holding_rig();
    press_hold(&mut s, "defer");
    s.run(60_000 + 15_000);
    let now = s.levels[0];
    assert!(now.abs_diff(80) <= 1, "{now}");
    press_hold(&mut s, "defer");
    assert_eq!(s.levels[0], now - 20);

    // above: coming back down, another press goes no higher than the first did
    let mut s = holding_rig();
    s.ui("setHolds", json!({ "dir": "above" }));
    press_hold(&mut s, "defer");
    s.run(60_000 + 10_000);
    press_hold(&mut s, "defer");
    assert_eq!(s.levels[0], 110);
}

#[test]
fn lowering_the_base_during_a_defer_brings_it_down_too() {
    let mut s = holding_rig();
    press_hold(&mut s, "defer");
    s.ui("bump", json!({ "ch": "A", "delta": -5 }));
    assert_eq!(s.levels[0], 65);
    s.run(2000);
    s.levels[0] = 55; // and turned down on the box
    s.patch_levels();
    s.run(2000);
    assert_eq!(s.levels[0], 55);
    assert_eq!(s.state()["channels"]["A"]["base"], 25);
}

#[test]
fn defer_offsets_from_the_level_the_box_is_really_at() {
    let mut s = Sim::new();
    s.soft = [60, 200]; // the box holds A down
    s.attach(40, 30);
    s.add("A", "TIDE", 300, 50);
    s.ui("play", json!({}));
    s.run(5000);
    assert_eq!(s.levels[0], 60);
    press_hold(&mut s, "defer");
    assert_eq!(s.levels[0], 40);

    // what a running override adds does not count: it is cancelled by the press
    let mut s = holding_rig();
    s.ui("override", json!({ "ch": "A", "delta": 30, "dur": 20, "wf": "SHADE" }));
    press_hold(&mut s, "defer");
    s.run(2000);
    assert_eq!(s.levels[0], 70);
}

// ---------- remote access over Tailscale ----------

fn served() -> RemoteStatus {
    RemoteStatus { route: Some(crate::remote::route_from_url("https://veda-terminal.ermine-fiordland.ts.net:4000").unwrap()), note: None }
}

/// A rig that can offer remote access, and the receiving end of the switch `remote.rs` would follow.
fn remote_rig(on_at_start: bool) -> (Sim, watch::Receiver<bool>) {
    let mut s = Sim::with(|c| c.remote = on_at_start);
    let (want, follow) = watch::channel(false);
    s.e.set_remote_link(want);
    s.net(NetEvent::Hello("9f3a21c4".into()));
    (s, follow)
}

#[test]
fn remote_access_is_off_by_default_and_the_page_is_told_when_it_cannot_be_offered() {
    let mut s = Sim::new();
    s.net(NetEvent::Hello("9f3a21c4".into()));
    let st = s.state();
    assert_eq!((st["remote"]["supported"].as_bool(), st["remote"]["on"].as_bool(), st["remote"]["active"].as_bool()), (Some(false), Some(false), Some(false)));
    assert_eq!(st["pairing"]["via"], "wifi");
    s.ui("setRemote", json!({ "on": true }));
    assert_eq!(s.state()["notice"]["text"], "Remote access is not offered in this run (it is not available when --relay-url is used).");
    assert_eq!(s.state()["remote"]["on"], false, "nothing was switched on");
    assert!(!s.dir.load_config().remote, "and nothing was saved");
}

#[test]
fn the_pairing_code_gives_the_tailscale_address_only_while_there_is_one() {
    let (mut s, follow) = remote_rig(false);
    assert_eq!((s.state()["remote"]["supported"].as_bool(), s.state()["remote"]["on"].as_bool()), (Some(true), Some(false)));
    assert!(!*follow.borrow());
    let wifi_qr = s.state()["pairing"]["qr"].clone();

    // switched on: the code does not change until the address has been found
    s.ui("setRemote", json!({ "on": true }));
    assert!(*follow.borrow(), "the switch remote.rs follows is on");
    assert_eq!(s.state()["pairing"]["url"], "ws://192.168.1.133:4000/v4?tid=9f3a21c4");
    assert_eq!((s.state()["remote"]["on"].as_bool(), s.state()["remote"]["active"].as_bool()), (Some(true), Some(false)));

    s.e.handle(EngineMsg::Remote(served()), s.now);
    let st = s.state();
    assert_eq!(st["pairing"]["url"], "wss://veda-terminal.ermine-fiordland.ts.net:4000/v4?tid=9f3a21c4");
    assert_eq!((st["pairing"]["via"].as_str(), st["pairing"]["ip"].as_str()), (Some("tailscale"), Some("veda-terminal.ermine-fiordland.ts.net:4000")));
    // the page loads the QR image from this address, and a browser keeps an image it has already loaded for the same address, so
    // the address has to change with what the code says, or the old code stays on screen
    assert_ne!(st["pairing"]["qr"], wifi_qr, "the QR image address changes when the address in the code does");
    assert!(st["pairing"]["qr"].as_str().unwrap().starts_with("/api/qr.svg?tid=9f3a21c4&v="));
    assert_eq!((st["remote"]["active"].as_bool(), st["remote"]["page"].as_str()), (Some(true), Some("https://veda-terminal.ermine-fiordland.ts.net:4000/")));

    // switched off: the Wi-Fi address is back at once, before remote.rs has said anything
    s.ui("setRemote", json!({ "on": false }));
    assert!(!*follow.borrow());
    let st = s.state();
    assert_eq!((st["pairing"]["url"].as_str(), st["pairing"]["via"].as_str()), (Some("ws://192.168.1.133:4000/v4?tid=9f3a21c4"), Some("wifi")));
    assert_eq!((st["remote"]["on"].as_bool(), st["remote"]["host"].is_null()), (Some(false), true));
    assert_eq!(st["pairing"]["qr"], wifi_qr, "and back to the first one, which a browser can show from what it already has");

    // a late report from before the switch went off changes nothing
    s.e.handle(EngineMsg::Remote(served()), s.now);
    assert_eq!(s.state()["pairing"]["via"], "wifi");
}

#[test]
fn the_switch_is_saved_and_follows_the_saved_setting_at_start() {
    let (mut s, _follow) = remote_rig(false);
    s.ui("setRemote", json!({ "on": true }));
    assert!(s.dir.load_config().remote, "saved in config.json");
    s.ui("setRemote", json!({ "on": false }));
    assert!(!s.dir.load_config().remote);

    // it was on when the program last ran: the switch starts on, so the address is looked for without anyone pressing anything
    let (_s, follow) = remote_rig(true);
    assert!(*follow.borrow());
}

#[test]
fn when_there_is_no_address_the_page_is_told_why_once_and_the_code_stays_on_wifi() {
    let (mut s, _follow) = remote_rig(false);
    s.ui("setRemote", json!({ "on": true }));
    let note = "No Tailscale Serve entry forwards to this console (port 4000).";
    let none = || RemoteStatus { route: None, note: Some(note.into()) };
    s.e.handle(EngineMsg::Remote(none()), s.now);
    let st = s.state();
    assert_eq!(st["notice"]["text"], format!("Remote access is on but not working. {note}"));
    assert_eq!((st["remote"]["on"].as_bool(), st["remote"]["active"].as_bool(), st["remote"]["note"].as_str()), (Some(true), Some(false), Some(note)));
    assert_eq!(st["pairing"]["via"], "wifi");

    // the same answer again is not announced again
    let seq = st["notice"]["seq"].clone();
    s.e.handle(EngineMsg::Remote(none()), s.now);
    assert_eq!(s.state()["notice"]["seq"], seq);

    // and once it is switched off the note goes with it
    s.ui("setRemote", json!({ "on": false }));
    assert!(s.state()["remote"]["note"].is_null());
}

#[test]
fn a_report_later_than_the_app_answer_window_does_not_make_a_second_step() {
    // Seen on the real box: set 50 and get 80 or 100. The step is relative (add intensity), the app answers it, and the
    // box's own level report follows a moment later. If that report takes longer than AFTER_ANSWER, the engine used to
    // decide the box was holding the level and sent the same step again from the old level, so the box went past the goal.
    let mut s = Sim::new();
    s.attach(0, 0);
    s.run(200);
    s.hold_reports = true;
    s.ui("intensity", json!({ "ch": "A", "target": 50 }));
    assert_eq!(s.ops(3, 0).iter().map(|d| d["v"].as_i64().unwrap()).collect::<Vec<_>>(), vec![50]);
    s.run(1200); // answered, but the report is later than 600 ms
    assert_eq!(s.ops(3, 0).len(), 1, "no second step while the report is still on its way; the box is at {}", s.levels[0]);
    s.release_report();
    s.run(2000);
    assert_eq!(s.levels[0], 50, "the box ends where it was asked to");
    assert_eq!(s.ops(3, 0).len(), 1);
}
