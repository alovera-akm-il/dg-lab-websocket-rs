//! Tests with more than one box: independent playback, the 2.0's own frames, a box dropping, and Stop reaching them all.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::*;
use crate::store::Library;

/// A simulated box behind an app.
struct Dev {
    app: &'static str,
    slot: &'static str,
    kind: &'static str,
    levels: [u32; 2],
    present: bool,
    /// The cap the app reports for each channel, if any.
    caps: [Option<u32>; 2],
}

struct Multi {
    e: Engine,
    out: mpsc::UnboundedReceiver<Value>,
    now: Instant,
    devs: Vec<Dev>,
    /// Every request the engine sent: (app, method, data).
    log: Vec<(String, String, Value)>,
}

impl Multi {
    fn new(devs: Vec<Dev>) -> Self {
        let dir = ConfigDir { path: std::env::temp_dir().join(format!("dgl-multi-{}-{}", std::process::id(), rand::random::<u32>())) };
        dir.ensure().unwrap();
        Self::build(devs, dir, &Workspace::default())
    }

    fn build(devs: Vec<Dev>, dir: ConfigDir, ws: &Workspace) -> Self {
        let saved = dir.load_config();
        let cfg = saved.clone();
        let (library, _) = Library::load(&dir, &cfg.library);
        let (out_tx, out) = mpsc::unbounded_channel();
        let now = Instant::now();
        let (e, _h, _rx) = Engine::new(cfg, saved, dir, library, ws, Pairing::default(), out_tx, now);
        Multi { e, out, now, devs, log: Vec::new() }
    }

    /// The same program started again with what the first one saved.
    fn restarted(mut self) -> Self {
        self.e.shutdown();
        let dir = self.e.dir.clone();
        let ws = crate::store::load_workspace(&dir);
        let devs = std::mem::take(&mut self.devs);
        let devs = devs.into_iter().map(|d| Dev { levels: [0, 0], ..d }).collect();
        Self::build(devs, dir, &ws)
    }

    /// A 3.0 and a 2.0 behind one app, both connected over Bluetooth.
    fn pair() -> Self {
        let mut m = Self::new(vec![
            Dev { app: "app1", slot: "slot-a", kind: "COYOTE_030", levels: [10, 10], present: true, caps: [None, None] },
            Dev { app: "app1", slot: "slot-b", kind: "COYOTE_020", levels: [5, 5], present: true, caps: [Some(120), Some(120)] },
        ]);
        m.connect();
        m
    }

    fn device(&self, i: usize) -> Value {
        let d = &self.devs[i];
        let ch = |c: usize| match d.caps[c] {
            Some(cap) => json!({ "intensityMax": cap, "comfortLimit": { "absoluteMax": cap, "comfortMax": cap / 2 } }),
            None => json!({}),
        };
        json!({ "slotId": d.slot, "name": "COYOTE", "type": d.kind,
                "props": { "intensityA": d.levels[0], "intensityB": d.levels[1], "power": 70 },
                "slotState": { "hasDevice": d.present, "channelA": ch(0), "channelB": ch(1) } })
    }

    fn net(&mut self, ev: NetEvent) {
        self.e.handle(EngineMsg::Net(ev), self.now);
    }

    fn event(&mut self, app: &str, ev: Value) {
        self.net(NetEvent::Data { client: app.into(), data: ev });
        self.pump();
    }

    /// Every app attaches and announces its boxes.
    fn connect(&mut self) {
        self.net(NetEvent::Hello("ctrl0001".into()));
        let mut apps: Vec<&'static str> = self.devs.iter().map(|d| d.app).collect();
        apps.dedup();
        for app in apps {
            self.net(NetEvent::Attached(app.into()));
            self.pump();
        }
    }

    fn set_present(&mut self, slot: &str, present: bool) {
        let i = self.devs.iter().position(|d| d.slot == slot).unwrap();
        self.devs[i].present = present;
        let app = self.devs[i].app;
        self.event(app, json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": slot, "slotState": { "hasDevice": present } }] }));
    }

    fn ui(&mut self, cmd: &str, arg: Value) {
        self.e.handle(EngineMsg::Ui(json!({ "cmd": cmd, "arg": arg })), self.now);
        self.pump();
    }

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
                let app = f["clientId"].as_str().unwrap_or("").to_string();
                let data = f["data"].clone();
                let (m, d, id) = (data["m"].as_str().unwrap_or("").to_string(), data["data"].clone(), data["reqId"].as_str().unwrap_or("").to_string());
                self.log.push((app.clone(), m.clone(), d.clone()));
                match m.as_str() {
                    "ping" => self.net(NetEvent::Data { client: app, data: json!({ "t": "resp", "reqId": id, "result": 1 }) }),
                    "devices.get" => {
                        let list: Vec<Value> = (0..self.devs.len()).filter(|&i| self.devs[i].app == app).map(|i| self.device(i)).collect();
                        self.net(NetEvent::Data { client: app, data: json!({ "t": "resp", "reqId": id, "result": { "devices": list } }) });
                    }
                    "device.op" => {
                        let Some(i) = self.devs.iter().position(|x| Some(x.slot) == d["s"].as_str()) else { continue };
                        let ch = d["c"].as_u64().unwrap_or(0) as usize;
                        let cap = self.devs[i].caps[ch].unwrap_or(200) as i64;
                        let new = match d["t"].as_u64() {
                            Some(3) => Some((self.devs[i].levels[ch] as i64 + d["v"].as_i64().unwrap()).clamp(0, cap) as u32),
                            Some(7) => Some(0),
                            _ => None,
                        };
                        if let Some(n) = new {
                            self.devs[i].levels[ch] = n;
                            self.net(NetEvent::Data { client: app.clone(), data: json!({ "t": "resp", "reqId": id, "result": { "reason": "completed" } }) });
                            let (slot, l) = (self.devs[i].slot, self.devs[i].levels);
                            self.net(NetEvent::Data { client: app, data: json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": slot, "props": { "intensityA": l[0], "intensityB": l[1] } }] }) });
                        }
                    }
                    _ => {}
                }
            }
        }
    }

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

    /// The `device.op` requests of one action sent to one box and channel.
    fn ops(&self, slot: &str, t: u64, ch: u64) -> Vec<Value> {
        self.log.iter().filter(|(_, m, d)| m == "device.op" && d["s"] == slot && d["t"] == t && d["c"] == ch).map(|(_, _, d)| d.clone()).collect()
    }

    fn frames(&self, slot: &str, ch: u64) -> Vec<String> {
        self.ops(slot, 0, ch).iter().flat_map(|d| d["v"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string())).collect()
    }

    fn clears(&self, slot: &str, ch: u64) -> usize {
        self.log.iter().filter(|(_, m, d)| m == "device.op.clear" && d["s"] == slot && d["c"] == ch).count()
    }

    fn add(&mut self, bx: &str, ch: &str, wf: &str, dur: u32) {
        self.ui("add", json!({ "box": bx, "ch": ch, "wf": wf, "dur": dur }));
    }
}

fn tidy(m: &Multi) -> Vec<String> {
    m.state()["boxes"].as_array().unwrap().iter().map(|b| b["key"].as_str().unwrap().to_string()).collect()
}

#[test]
fn two_boxes_connected_are_two_boxes() {
    let m = Multi::pair();
    assert_eq!(m.state()["link"], "ready");
    assert_eq!(tidy(&m), ["box-1", "box-2"]);
    let b = &m.state()["boxes"];
    assert_eq!((b[0]["type"].as_str(), b[0]["connected"].as_bool()), (Some("COYOTE_030"), Some(true)));
    assert_eq!((b[1]["type"].as_str(), b[1]["label"].as_str()), (Some("COYOTE_020"), Some("Coyote 2.0")));
    assert_eq!(b[1]["name"], "Box 2");
    // the top level still describes the first box, for a page that knows of one
    assert_eq!(m.state()["device"]["slotId"], "slot-a");
    assert_eq!(m.state()["channels"]["A"]["base"], 10);
}

#[test]
fn each_box_takes_the_frames_it_understands() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 30);
    m.add("box-2", "A", "TIDE", 30);
    m.ui("play", json!({ "box": "all", "ch": "A" }));
    m.run(2000);
    let (f3, f2) = (m.frames("slot-a", 0), m.frames("slot-b", 0));
    assert!(!f3.is_empty() && !f2.is_empty());
    assert!(f3.iter().all(|f| f.len() == 16), "a 3.0 takes eight bytes per 100 ms");
    assert!(f2.iter().all(|f| f.len() == 6), "a 2.0 takes three");
    assert_eq!(f2, crate::pulse2::convert(&f3[..f2.len()]).to_vec(), "the 2.0 plays the same waveform, converted");
    assert!(m.ops("slot-a", 0, 0).iter().all(|d| d.get("ver").is_none()));
    assert!(m.ops("slot-b", 0, 0).iter().all(|d| d["ver"] == 2));
    assert!(m.frames("slot-a", 1).is_empty() && m.frames("slot-b", 1).is_empty(), "channel B of neither box was asked to play");
}

#[test]
fn a_command_names_its_box_and_defaults_to_the_first() {
    let mut m = Multi::pair();
    m.add("box-2", "A", "BUBBLE", 30);
    assert_eq!(m.state()["boxes"][1]["playlists"]["A"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(m.state()["boxes"][0]["playlists"]["A"]["items"].as_array().unwrap().len(), 0);
    m.ui("add", json!({ "ch": "A", "wf": "TIDE", "dur": 30 })); // no box named
    assert_eq!(m.state()["boxes"][0]["playlists"]["A"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(m.state()["playlists"]["A"]["items"].as_array().unwrap().len(), 1, "the top level is the first box");
    m.add("box-9", "A", "TIDE", 30); // no such box
    assert_eq!(m.state()["boxes"].as_array().unwrap().len(), 2);
    assert_eq!(m.state()["boxes"][1]["playlists"]["A"]["items"].as_array().unwrap().len(), 1, "nothing was added anywhere");
}

#[test]
fn pausing_one_box_leaves_the_other_playing() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 60);
    m.add("box-2", "A", "TIDE", 60);
    m.ui("play", json!({ "box": "all", "ch": "A" }));
    m.run(1000);
    m.ui("pause", json!({ "box": "box-2", "ch": "A" }));
    let (a_before, b_before) = (m.frames("slot-a", 0).len(), m.frames("slot-b", 0).len());
    assert_eq!(m.clears("slot-b", 0), 1);
    assert_eq!(m.clears("slot-a", 0), 0);
    m.run(5000);
    assert!(m.frames("slot-a", 0).len() > a_before, "box 1 keeps queueing frames");
    assert_eq!(m.frames("slot-b", 0).len(), b_before, "box 2 is paused");
    assert_eq!(m.state()["boxes"][1]["playlists"]["A"]["status"], "paused");
    assert_eq!(m.state()["boxes"][0]["playlists"]["A"]["status"], "playing");
}

#[test]
fn a_box_that_drops_stops_alone() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 60);
    m.add("box-2", "A", "TIDE", 60);
    m.ui("sessionStart", json!({}));
    m.run(2000);
    assert_eq!(m.state()["session"]["status"], "running");
    m.set_present("slot-b", false);
    assert_eq!(m.state()["link"], "ready", "one box is still there");
    assert_eq!(m.state()["boxes"][1]["connected"], false);
    assert_eq!(m.state()["boxes"][1]["playlists"]["A"]["status"], "stopped");
    assert_eq!(m.state()["boxes"][0]["playlists"]["A"]["status"], "playing");
    assert_eq!(m.state()["session"]["status"], "running", "the others carry on");
    let sent = m.frames("slot-b", 0).len();
    m.run(3000);
    assert_eq!(m.frames("slot-b", 0).len(), sent, "nothing more goes to the box that dropped");
    m.set_present("slot-b", true);
    assert_eq!(m.state()["boxes"][1]["connected"], true, "it comes back as the same box");
    assert_eq!(m.state()["boxes"].as_array().unwrap().len(), 2);
    assert_eq!(m.state()["boxes"][1]["playlists"]["A"]["items"].as_array().unwrap().len(), 1, "with its playlist");
    assert_eq!(m.state()["boxes"][1]["playlists"]["A"]["status"], "stopped", "and does not restart by itself");
}

#[test]
fn the_session_ends_when_the_last_box_goes() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 60);
    m.ui("sessionStart", json!({}));
    m.run(1000);
    m.set_present("slot-a", false);
    assert_eq!(m.state()["session"]["status"], "running", "box 2 is still connected");
    m.set_present("slot-b", false);
    assert_eq!(m.state()["session"]["status"], "stopped");
    assert_eq!(m.state()["link"], "attached");
}

#[test]
fn stop_reaches_every_box() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 60);
    m.add("box-2", "B", "TIDE", 60);
    m.ui("play", json!({ "box": "all" }));
    m.run(1000);
    m.ui("stopAll", json!({}));
    for slot in ["slot-a", "slot-b"] {
        for ch in 0..2 {
            assert!(!m.ops(slot, 7, ch).is_empty(), "{slot} channel {ch} was set to 0");
        }
    }
    m.run(3000);
    let s = m.state();
    for b in s["boxes"].as_array().unwrap() {
        assert_eq!((b["channels"]["A"]["base"].as_u64(), b["channels"]["B"]["base"].as_u64()), (Some(0), Some(0)));
        assert_eq!((b["playlists"]["A"]["status"].as_str(), b["playlists"]["B"]["status"].as_str()), (Some("stopped"), Some("stopped")));
    }
}

#[test]
fn levels_and_limits_belong_to_each_box() {
    let mut m = Multi::pair();
    assert_eq!(m.state()["boxes"][0]["channels"]["A"]["cap"], 200);
    assert_eq!(m.state()["boxes"][1]["channels"]["A"]["cap"], 120, "the 2.0's app limit");
    m.ui("intensity", json!({ "box": "box-2", "ch": "A", "target": 150 }));
    assert_eq!(m.state()["boxes"][1]["channels"]["A"]["base"], 120, "held to the box's own limit");
    m.ui("intensity", json!({ "box": "box-1", "ch": "A", "target": 150 }));
    assert_eq!(m.state()["boxes"][0]["channels"]["A"]["base"], 150);
    m.run(2000);
    assert_eq!(m.devs[0].levels[0], 150, "the steps went to box 1");
    assert_eq!(m.devs[1].levels[0], 120, "and to box 2, which is capped");
}

#[test]
fn an_override_goes_to_the_boxes_named() {
    let mut m = Multi::pair();
    m.ui("override", json!({ "box": "box-2", "ch": "AB", "delta": 10, "dur": 5, "wf": "SHADE" }));
    assert!(!m.frames("slot-b", 0).is_empty() && !m.frames("slot-b", 1).is_empty());
    assert!(m.frames("slot-a", 0).is_empty(), "box 1 was not named");
    assert!(m.ops("slot-b", 0, 0).iter().all(|d| d["ver"] == 2), "the 2.0's override frames are converted too");
    assert!(m.state()["boxes"][1]["overrides"]["A"].is_object());
    assert!(m.state()["boxes"][0]["overrides"]["A"].is_null());
}

#[test]
fn the_only_box_returning_under_a_new_id_keeps_its_playlists() {
    let mut m = Multi::new(vec![Dev { app: "app1", slot: "slot-a", kind: "COYOTE_030", levels: [0, 0], present: true, caps: [None, None] }]);
    m.connect();
    m.add("box-1", "A", "TIDE", 30);
    m.set_present("slot-a", false);
    // the same box, announced again by the app under another ID
    m.devs[0].slot = "slot-z";
    m.devs[0].present = true;
    m.event("app1", json!({ "t": "ev", "ev": "devices.snapshot", "devices": [m.device(0)] }));
    assert_eq!(m.state()["boxes"].as_array().unwrap().len(), 1, "one box, not two");
    assert_eq!(m.state()["boxes"][0]["connected"], true);
    assert_eq!(m.state()["boxes"][0]["playlists"]["A"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(m.state()["boxes"][0]["ids"], json!(["slot-a", "slot-z"]));
}

#[test]
fn a_second_box_under_a_new_id_is_a_new_box() {
    let mut m = Multi::pair();
    m.set_present("slot-b", false);
    m.devs[1].slot = "slot-q";
    m.devs[1].present = true;
    m.event("app1", json!({ "t": "ev", "ev": "devices.snapshot", "devices": [m.device(0), m.device(1)] }));
    // with two boxes known, a new ID is not guessed to be the missing one
    assert_eq!(m.state()["boxes"].as_array().unwrap().len(), 3);
    assert_eq!(m.state()["boxes"][1]["connected"], false);
    assert_eq!(m.state()["boxes"][2]["connected"], true);
}

#[test]
fn boxes_on_two_phones_each_answer_to_their_own_app() {
    let mut m = Multi::new(vec![
        Dev { app: "app1", slot: "slot-a", kind: "COYOTE_030", levels: [0, 0], present: true, caps: [None, None] },
        Dev { app: "app2", slot: "slot-b", kind: "COYOTE_030", levels: [0, 0], present: true, caps: [None, None] },
    ]);
    m.connect();
    m.add("box-1", "A", "TIDE", 30);
    m.add("box-2", "A", "TIDE", 30);
    m.ui("play", json!({ "box": "all", "ch": "A" }));
    m.run(1000);
    let to = |app: &str, slot: &str| m.log.iter().any(|(a, mth, d)| a == app && mth == "device.op" && d["s"] == slot);
    assert!(to("app1", "slot-a") && to("app2", "slot-b"));
    assert!(!to("app1", "slot-b") && !to("app2", "slot-a"), "a box is only ever addressed through its own app");
}

#[test]
fn stopping_one_box_leaves_the_other_playing() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 60);
    m.add("box-2", "A", "TIDE", 60);
    m.ui("sessionStart", json!({}));
    m.run(1000);
    m.ui("stopBox", json!({ "box": "box-2" }));
    assert!(!m.ops("slot-b", 7, 0).is_empty() && !m.ops("slot-b", 7, 1).is_empty(), "box 2 was set to 0");
    assert!(m.ops("slot-a", 7, 0).is_empty(), "box 1 was not touched");
    assert_eq!(m.state()["boxes"][1]["playlists"]["A"]["status"], "stopped");
    assert_eq!(m.state()["boxes"][0]["playlists"]["A"]["status"], "playing");
    assert_eq!(m.state()["session"]["status"], "running");
    m.ui("stopBox", json!({ "box": "box-1" }));
    m.run(500);
    assert_eq!(m.state()["session"]["status"], "finished", "the session ends when nothing is left playing");
    m.ui("stopBox", json!({ "box": "box-9" })); // unknown: ignored
}

#[test]
fn a_box_can_be_renamed_and_the_name_is_kept() {
    let mut m = Multi::pair();
    m.ui("renameBox", json!({ "box": "box-2", "name": "  Left leg  " }));
    assert_eq!(m.state()["boxes"][1]["name"], "Left leg");
    m.ui("renameBox", json!({ "box": "box-2", "name": "   " }));
    assert_eq!(m.state()["boxes"][1]["name"], "Left leg", "an empty name is ignored");
    let m = m.restarted();
    assert_eq!(m.state()["boxes"][1]["name"], "Left leg");
}

#[test]
fn boxes_and_their_playlists_survive_a_restart_and_find_their_ids_again() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 30);
    m.add("box-2", "B", "BUBBLE", 45);
    let mut m = m.restarted();
    // before anything connects: both boxes are known, not connected, and hold their playlists
    assert_eq!(tidy(&m), ["box-1", "box-2"]);
    assert_eq!(m.state()["boxes"][1]["type"], "COYOTE_020");
    assert_eq!(m.state()["boxes"][1]["connected"], false);
    assert_eq!(m.state()["boxes"][1]["playlists"]["B"]["items"][0]["wf"], "BUBBLE");
    assert_eq!(m.state()["boxes"][0]["playlists"]["A"]["items"][0]["wf"], "TIDE");
    assert_eq!(m.state()["link"], "waiting");
    // the apps announce them in the other order, and each still finds its own box
    m.devs.reverse();
    m.connect();
    let s = m.state();
    assert_eq!(s["boxes"].as_array().unwrap().len(), 2, "no third box appeared");
    assert_eq!(s["boxes"][0]["device"]["slotId"], "slot-a");
    assert_eq!(s["boxes"][1]["device"]["slotId"], "slot-b");
    assert_eq!((s["boxes"][0]["connected"].as_bool(), s["boxes"][1]["connected"].as_bool()), (Some(true), Some(true)));
}

#[test]
fn detect_lists_every_connected_device_including_ones_we_cannot_drive() {
    let mut m = Multi::new(vec![
        Dev { app: "app1", slot: "slot-a", kind: "COYOTE_030", levels: [0, 0], present: true, caps: [None, None] },
        Dev { app: "app1", slot: "slot-b", kind: "COYOTE_020", levels: [0, 0], present: true, caps: [None, None] },
        Dev { app: "app1", slot: "slot-o", kind: "OVC_1", levels: [0, 0], present: true, caps: [None, None] },
        Dev { app: "app1", slot: "slot-x", kind: "COYOTE_030", levels: [0, 0], present: false, caps: [None, None] },
    ]);
    m.connect();
    let d = m.state()["devices"].clone();
    let d = d.as_array().unwrap();
    assert_eq!(d.len(), 3, "a device that is not connected over Bluetooth is not listed");
    let by = |slot: &str| d.iter().find(|x| x["slotId"] == slot).unwrap().clone();
    assert_eq!((by("slot-a")["box"].as_str(), by("slot-a")["label"].as_str()), (Some("box-1"), Some("Coyote 3.0")));
    assert_eq!((by("slot-b")["box"].as_str(), by("slot-b")["label"].as_str()), (Some("box-2"), Some("Coyote 2.0")));
    assert_eq!((by("slot-o")["box"].is_null(), by("slot-o")["type"].as_str()), (true, Some("OVC_1")), "an Opossum is seen but not driven");
    assert_eq!(by("slot-a")["app"], "app1");
    m.set_present("slot-b", false);
    assert_eq!(m.state()["devices"].as_array().unwrap().len(), 2, "it drops out of the list when it disconnects");
}

#[test]
fn a_session_holds_every_box_and_loading_it_sets_each_one() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 60);
    m.add("box-2", "A", "BUBBLE", 45);
    m.add("box-2", "B", "CLIMB", 30);
    m.ui("intensity", json!({ "box": "box-1", "ch": "A", "target": 30 }));
    m.ui("intensity", json!({ "box": "box-2", "ch": "B", "target": 40 }));
    m.ui("sessionLength", json!({ "length": 1200 }));
    m.ui("saveSession", json!({ "name": "Both" }));
    let file: Value = serde_json::from_str(&std::fs::read_to_string(m.e.dir.file("sessions/both.json")).unwrap()).unwrap();
    assert_eq!(file["A"]["base"], 30, "the first box's channels are the top-level A and B");
    assert_eq!(file["boxes"][0]["key"], "box-2");
    assert_eq!((file["boxes"][0]["B"]["base"].as_u64(), file["boxes"][0]["A"]["items"][0]["wf"].as_str()), (Some(40), Some("BUBBLE")));

    // change everything, then load it back
    m.ui("clear", json!({ "box": "all" }));
    m.ui("intensity", json!({ "box": "box-1", "ch": "A", "target": 5 }));
    m.ui("intensity", json!({ "box": "box-2", "ch": "B", "target": 0 }));
    m.ui("sessionLength", json!({ "length": 60 }));
    m.ui("loadSession", json!({ "name": "Both" }));
    let s = m.state();
    assert_eq!(s["session"]["length"], 1200);
    assert_eq!((s["boxes"][0]["channels"]["A"]["base"].as_u64(), s["boxes"][1]["channels"]["B"]["base"].as_u64()), (Some(30), Some(40)));
    assert_eq!(s["boxes"][0]["playlists"]["A"]["items"][0]["wf"], "TIDE");
    assert_eq!((s["boxes"][1]["playlists"]["A"]["items"][0]["wf"].as_str(), s["boxes"][1]["playlists"]["B"]["items"][0]["wf"].as_str()), (Some("BUBBLE"), Some("CLIMB")));
    assert_eq!(s["session"]["dirty"], false);
    m.run(3000);
    assert_eq!((m.devs[0].levels[0], m.devs[1].levels[1]), (30, 40), "each box is steered to its own loaded level");
    assert!(m.frames("slot-a", 0).is_empty() && m.frames("slot-b", 0).is_empty(), "loading plays nothing");
}

/// Rewrites a saved session file, then makes the engine read it again.
fn edit_session(m: &mut Multi, file: &str, f: impl FnOnce(&mut Value)) {
    let path = m.e.dir.file(&format!("sessions/{file}.json"));
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    f(&mut v);
    std::fs::write(&path, v.to_string()).unwrap();
    let (library, _) = Library::load(&m.e.dir, &m.e.saved.library);
    m.e.library = library;
}

fn notice(m: &Multi) -> String {
    m.state()["notice"]["text"].as_str().unwrap_or("").to_string()
}

#[test]
fn a_session_that_uses_a_box_the_program_no_longer_has_is_refused_and_says_so() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 60);
    m.add("box-2", "A", "BUBBLE", 45);
    m.ui("saveSession", json!({ "name": "Many" }));
    edit_session(&mut m, "many", |v| {
        let mut extra = v["boxes"][0].clone();
        extra["key"] = "box-7".into();
        extra["name"] = "Box 7".into();
        v["boxes"].as_array_mut().unwrap().push(extra);
    });
    m.ui("clear", json!({ "box": "all" }));
    m.ui("loadSession", json!({ "name": "Many" }));
    assert_eq!(m.state()["boxes"].as_array().unwrap().len(), 2, "no box was made for the unknown one");
    assert!(notice(&m).contains("Box 7") && notice(&m).contains("no longer has"), "{}", notice(&m));
    assert!(m.state()["boxes"][1]["playlists"]["A"]["items"].as_array().unwrap().is_empty(), "nothing was loaded");
}

#[test]
fn an_unknown_box_with_nothing_to_play_in_a_session_is_just_skipped() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 60);
    m.ui("saveSession", json!({ "name": "One" }));
    edit_session(&mut m, "one", |v| {
        let mut extra = v["boxes"][0].clone();
        extra["key"] = "box-7".into();
        v["boxes"].as_array_mut().unwrap().push(extra);
    });
    m.ui("clear", json!({ "box": "all" }));
    m.ui("loadSession", json!({ "name": "One" }));
    assert_eq!(notice(&m), "");
    assert_eq!(m.state()["boxes"][0]["playlists"]["A"]["items"].as_array().unwrap().len(), 1);
}

#[test]
fn a_box_that_is_not_connected_keeps_its_level_when_a_session_loads() {
    let mut m = Multi::pair();
    m.add("box-2", "A", "TIDE", 60);
    m.ui("intensity", json!({ "box": "box-2", "ch": "A", "target": 50 }));
    m.ui("saveSession", json!({ "name": "Two" }));
    m.ui("intensity", json!({ "box": "box-2", "ch": "A", "target": 20 }));
    m.set_present("slot-b", false);
    m.ui("loadSession", json!({ "name": "Two" }));
    assert_eq!(m.state()["boxes"][1]["playlists"]["A"]["items"].as_array().unwrap().len(), 1, "its playlist still loads");
    assert_eq!(m.state()["boxes"][1]["channels"]["A"]["base"], 20, "but the saved 50 is not put on a box that is not there");
}

#[test]
fn a_session_that_uses_several_boxes_cannot_be_loaded_with_only_one_connected() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 60);
    m.add("box-2", "A", "BUBBLE", 45);
    m.ui("intensity", json!({ "box": "box-1", "ch": "A", "target": 30 }));
    m.ui("saveSession", json!({ "name": "Both" }));
    m.ui("clear", json!({ "box": "all" }));
    m.ui("intensity", json!({ "box": "box-1", "ch": "A", "target": 5 }));
    m.set_present("slot-b", false);
    m.ui("loadSession", json!({ "name": "Both" }));
    let n = notice(&m);
    assert!(n.contains("uses 2 boxes") && n.contains("Box 1 and Box 2") && n.contains("Box 2 is not connected"), "{n}");
    let s = m.state();
    assert_eq!(s["boxes"][0]["channels"]["A"]["base"], 5, "no level was changed");
    assert!(s["boxes"][0]["playlists"]["A"]["items"].as_array().unwrap().is_empty(), "and no playlist was loaded");
    assert_eq!(s["session"]["dirty"], true, "the session is still the edited one it was: nothing was replaced");
    // with the second box back it loads
    m.set_present("slot-b", true);
    m.ui("loadSession", json!({ "name": "Both" }));
    assert_eq!(m.state()["boxes"][0]["channels"]["A"]["base"], 30);
    assert_eq!(m.state()["boxes"][1]["playlists"]["A"]["items"].as_array().unwrap().len(), 1);
}

#[test]
fn a_session_that_uses_one_box_loads_whatever_else_is_connected_or_not() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 60);
    m.ui("saveSession", json!({ "name": "Solo" }));
    m.ui("clear", json!({ "box": "all" }));
    m.set_present("slot-b", false);
    m.ui("loadSession", json!({ "name": "Solo" }));
    assert_eq!(notice(&m), "");
    assert_eq!(m.state()["boxes"][0]["playlists"]["A"]["items"].as_array().unwrap().len(), 1);
    // and while nothing at all is connected, to get a playlist ready
    m.ui("clear", json!({ "box": "all" }));
    m.set_present("slot-a", false);
    m.ui("loadSession", json!({ "name": "Solo" }));
    assert_eq!(m.state()["boxes"][0]["playlists"]["A"]["items"].as_array().unwrap().len(), 1);
}

#[test]
fn a_session_with_several_boxes_wants_them_all_even_with_none_connected() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 60);
    m.add("box-2", "B", "CLIMB", 30);
    m.ui("saveSession", json!({ "name": "Both" }));
    m.ui("clear", json!({ "box": "all" }));
    m.set_present("slot-a", false);
    m.set_present("slot-b", false);
    m.ui("loadSession", json!({ "name": "Both" }));
    assert!(notice(&m).contains("Box 1 and Box 2 are not connected"), "{}", notice(&m));
}

#[test]
fn a_session_saved_before_boxes_had_keys_loads_onto_the_first_box() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 60);
    m.ui("saveSession", json!({ "name": "Old" }));
    edit_session(&mut m, "old", |v| {
        v.as_object_mut().unwrap().remove("box_key");
        v.as_object_mut().unwrap().remove("boxes");
    });
    m.ui("clear", json!({ "box": "all" }));
    m.ui("loadSession", json!({ "name": "Old" }));
    assert_eq!(notice(&m), "");
    assert_eq!(m.state()["boxes"][0]["playlists"]["A"]["items"].as_array().unwrap().len(), 1);
}

#[test]
fn a_connected_box_cannot_be_forgotten_and_the_page_is_told_why() {
    let mut m = Multi::pair();
    m.ui("forgetBox", json!({ "box": "box-2" }));
    assert_eq!(m.state()["boxes"].as_array().unwrap().len(), 2);
    assert!(notice(&m).contains("Box 2 is connected"), "{}", notice(&m));
}

#[test]
fn a_box_that_is_not_connected_can_be_forgotten_with_its_playlists() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 60);
    m.add("box-2", "B", "CLIMB", 30);
    m.set_present("slot-b", false);
    m.ui("forgetBox", json!({ "box": "box-2" }));
    assert_eq!(tidy(&m), ["box-1"]);
    assert_eq!(m.state()["boxes"][0]["playlists"]["A"]["items"].as_array().unwrap().len(), 1, "the other box is untouched");
    let m = m.restarted();
    assert_eq!(tidy(&m), ["box-1"], "and it stays forgotten after a restart");
}

#[test]
fn forgetting_the_first_box_moves_the_others_up_and_everything_still_reaches_the_right_box() {
    let mut m = Multi::pair();
    m.add("box-2", "A", "TIDE", 60);
    m.set_present("slot-a", false);
    m.ui("forgetBox", json!({ "box": "box-1" }));
    assert_eq!(tidy(&m), ["box-2"]);
    let s = m.state();
    assert_eq!(s["device"]["slotId"], "slot-b", "the top level is now the box that was second");
    assert_eq!(s["playlists"]["A"]["items"].as_array().unwrap().len(), 1);
    // a command with no box goes to the box that is now first, and its level steps reach the right device
    m.ui("intensity", json!({ "ch": "A", "target": 33 }));
    m.run(2000);
    assert_eq!(m.devs[1].levels[0], 33);
    assert_eq!(m.devs[0].levels[0], 10, "the forgotten box's device was not touched");
    m.ui("play", json!({ "ch": "A" }));
    m.run(1500);
    assert!(!m.frames("slot-b", 0).is_empty() && m.frames("slot-a", 0).is_empty());
}

#[test]
fn a_step_in_flight_for_a_later_box_survives_an_earlier_box_being_forgotten() {
    let mut m = Multi::pair();
    m.set_present("slot-a", false);
    // box 2 has a level step waiting for its answer when box 1 is removed
    m.ui("intensity", json!({ "box": "box-2", "ch": "A", "target": 60 }));
    m.e.tick(m.now + Duration::from_millis(100));
    m.ui("forgetBox", json!({ "box": "box-1" }));
    m.run(3000);
    assert_eq!(m.devs[1].levels[0], 60);
}

#[test]
fn the_last_box_is_made_new_not_removed_and_takes_the_next_box_that_connects() {
    let mut m = Multi::new(vec![Dev { app: "app1", slot: "slot-a", kind: "COYOTE_030", levels: [0, 0], present: true, caps: [None, None] }]);
    m.connect();
    m.add("box-1", "A", "TIDE", 60);
    m.set_present("slot-a", false);
    m.ui("forgetBox", json!({ "box": "box-1" }));
    let s = m.state();
    assert_eq!(s["boxes"].as_array().unwrap().len(), 1);
    assert_eq!(s["boxes"][0]["key"], "box-2", "a new key, not the forgotten one's");
    assert!(s["boxes"][0]["playlists"]["A"]["items"].as_array().unwrap().is_empty());
    assert_eq!(s["boxes"][0]["ids"], json!([]));
    // a different box connects and takes it
    m.devs.push(Dev { app: "app1", slot: "slot-new", kind: "COYOTE_030", levels: [0, 0], present: true, caps: [None, None] });
    m.event("app1", json!({ "t": "ev", "ev": "devices.snapshot", "devices": [m.device(1)] }));
    assert_eq!(tidy(&m), ["box-2"]);
    assert_eq!(m.state()["boxes"][0]["connected"], true);
}

#[test]
fn a_forgotten_boxs_key_is_never_given_to_another_box_even_after_a_restart() {
    let mut m = Multi::pair();
    m.set_present("slot-b", false);
    m.ui("forgetBox", json!({ "box": "box-2" }));
    let mut m = m.restarted();
    m.devs.truncate(1);
    m.devs.push(Dev { app: "app1", slot: "slot-c", kind: "COYOTE_030", levels: [0, 0], present: true, caps: [None, None] });
    m.connect();
    assert_eq!(tidy(&m), ["box-1", "box-3"], "box-2 stays retired");
}

#[test]
fn a_session_does_not_find_a_forgotten_box_in_a_new_one() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 60);
    m.add("box-2", "A", "BUBBLE", 45);
    m.ui("saveSession", json!({ "name": "Both" }));
    m.set_present("slot-b", false);
    m.ui("forgetBox", json!({ "box": "box-2" }));
    m.devs[1].slot = "slot-c";
    m.devs[1].present = true;
    m.event("app1", json!({ "t": "ev", "ev": "devices.snapshot", "devices": [m.device(0), m.device(1)] }));
    assert_eq!(tidy(&m), ["box-1", "box-3"]);
    m.ui("loadSession", json!({ "name": "Both" }));
    assert!(notice(&m).contains("no longer has") && notice(&m).contains("Box 2"), "{}", notice(&m));
}

#[test]
fn clearing_the_session_empties_every_box_and_forgets_which_session_it_was() {
    let mut m = Multi::pair();
    m.add("box-1", "A", "TIDE", 60);
    m.add("box-2", "B", "CLIMB", 30);
    m.ui("intensity", json!({ "box": "box-1", "ch": "A", "target": 30 }));
    m.ui("sessionLength", json!({ "length": 900 }));
    m.ui("saveSession", json!({ "name": "Both" }));
    m.ui("sessionStart", json!({}));
    m.run(2000);
    m.ui("override", json!({ "box": "box-1", "ch": "B", "delta": 5, "dur": 30, "wf": "SHADE" }));
    assert!(m.clears("slot-a", 0) == 0);
    m.ui("clearSession", json!({}));
    let s = m.state();
    for b in s["boxes"].as_array().unwrap() {
        for c in ["A", "B"] {
            assert!(b["playlists"][c]["items"].as_array().unwrap().is_empty(), "{} {c} was emptied", b["key"]);
            assert_eq!(b["playlists"][c]["status"], "stopped");
            assert_eq!(b["playlists"][c]["name"], json!(null));
            assert!(b["overrides"][c].is_null(), "overrides are cancelled");
        }
    }
    assert_eq!((s["session"]["status"].as_str(), s["session"]["name"].is_null(), s["session"]["dirty"].as_bool()), (Some("stopped"), true, Some(false)));
    assert!(m.clears("slot-a", 0) >= 1 && m.clears("slot-b", 1) >= 1, "what was queued on the boxes is cleared");
    assert_eq!(s["boxes"][0]["channels"]["A"]["base"], 30, "the base level belongs to the box and is left alone");
    assert_eq!(s["session"]["length"], 900, "and so is the length");
    assert_eq!(s["saved"]["sessions"].as_array().unwrap().len(), 1, "the saved session is not deleted");
    m.run(3000);
    assert!(m.ops("slot-a", 0, 0).iter().all(|d| d["v"].as_array().is_some_and(|v| v.len() <= 100)), "no more frames are sent once cleared");
    // and it can be loaded again
    m.ui("loadSession", json!({ "name": "Both" }));
    assert_eq!(m.state()["boxes"][1]["playlists"]["B"]["items"].as_array().unwrap().len(), 1);
}

#[test]
fn clearing_when_nothing_is_loaded_is_harmless() {
    let mut m = Multi::pair();
    m.ui("clearSession", json!({}));
    assert_eq!(m.state()["session"]["status"], "stopped");
    assert_eq!(m.state()["boxes"].as_array().unwrap().len(), 2);
}


#[test]
fn a_hold_reaches_every_box_it_is_sent_to_and_each_from_its_own_base() {
    let mut m = Multi::pair(); // box 1 at 10, box 2 at 5
    m.ui("setHolds", json!({ "dir": "above", "amount": 7 }));
    m.ui("holdPress", json!({ "kind": "defer", "box": "all" }));
    m.run(500);
    assert_eq!((m.devs[0].levels, m.devs[1].levels), ([17, 17], [12, 12]));
    m.ui("holdPress", json!({ "kind": "backoff", "box": "all" }));
    m.run(500);
    assert_eq!((m.devs[0].levels, m.devs[1].levels), ([0, 0], [0, 0]));
    m.run(61_000);
    assert_eq!((m.devs[0].levels, m.devs[1].levels), ([10, 10], [5, 5]));
}
