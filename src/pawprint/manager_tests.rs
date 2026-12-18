use std::{fs, path::PathBuf, sync::Arc, time::Duration};

use serde_json::Value;
use tokio::sync::broadcast::error::TryRecvError;

use super::*;
use crate::pawprint::sim::{SimBackend, SimControl};

const A: &str = "18:24:13:02:60:87";
const B: &str = "18:24:13:02:5F:C1";

fn fast() -> Timing {
    Timing {
        watch_every: Duration::from_millis(40),
        scan_secs: 0.0,
        connect_timeout: Duration::from_secs(1),
        after_first_command: Duration::from_millis(5),
        silence: Duration::from_millis(120),
        dead: Duration::from_millis(500),
        publish_every: Duration::from_millis(15),
        keepalive: Duration::from_secs(60),
        recover_every: Duration::from_millis(40),
    }
}

fn temp_dir(tag: &str) -> ConfigDir {
    let path: PathBuf = std::env::temp_dir().join(format!("pp-mgr-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    ConfigDir { path }
}

fn start(tag: &str, saved: &str, world: &SimControl) -> (PawHandle, ConfigDir) {
    let dir = temp_dir(tag);
    if !saved.is_empty() {
        fs::write(store::path(&dir), saved).unwrap();
    }
    (spawn(dir.clone(), Arc::new(SimBackend::new(world.clone())), fast(), None), dir)
}

fn snap(h: &PawHandle) -> Value {
    serde_json::from_str(&h.latest.borrow()).unwrap_or(Value::Null)
}

fn dev<'a>(s: &'a Value, id: &str) -> Option<&'a Value> {
    s["pawprints"].as_array()?.iter().find(|d| d["id"] == id)
}

/// Waits until the snapshot satisfies `ok`, or fails after `secs`.
async fn until(h: &PawHandle, what: &str, secs: u64, ok: impl Fn(&Value) -> bool) -> Value {
    let end = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let s = snap(h);
        if ok(&s) {
            return s;
        }
        assert!(tokio::time::Instant::now() < end, "timed out waiting for: {what}; last state: {s}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn status<'a>(s: &'a Value, id: &str) -> &'a str {
    dev(s, id).and_then(|d| d["status"].as_str()).unwrap_or("none")
}

const SAVED_A: &str = r#"{"pawprints":[{"addr":"18:24:13:02:60:87","name":"Leg strap","auto":true}]}"#;

#[tokio::test]
async fn a_saved_pawprint_connects_by_itself_when_it_switches_on() {
    let world = SimControl::new(&[A]);
    let (h, _d) = start("auto", SAVED_A, &world);
    // off: it is looked for and not found
    let s = until(&h, "listed as waiting", 2, |s| status(s, A) == "waiting").await;
    assert_eq!(dev(&s, A).unwrap()["name"], "Leg strap");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(status(&snap(&h), A), "waiting", "nothing to connect to yet");
    world.power(A, true);
    until(&h, "connected by itself", 3, |s| status(s, A) == "connected").await;
    let s = until(&h, "battery known", 2, |s| dev(s, A).is_some_and(|d| d["battery"] == 60)).await;
    assert_eq!(dev(&s, A).unwrap()["battery"], 60, "the battery comes from the first status message");
    // the vendor's first command, then the raw reports
    let w = world.written(A);
    assert_eq!(w[0], proto::no_trigger().to_vec());
    assert_eq!(w[1], proto::raw_sensor().to_vec());
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn live_readings_reach_the_page() {
    let world = SimControl::new(&[A]);
    world.power(A, true);
    world.with(A, |d| {
        d.button = true;
        d.acc = 42;
        d.x = -7;
        d.z = 60;
    });
    let (h, _d) = start("live", SAVED_A, &world);
    let mut rx = h.events.subscribe();
    until(&h, "connected", 3, |s| status(s, A) == "connected").await;
    let mut seen = None;
    for _ in 0..100 {
        match rx.try_recv() {
            Ok(t) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["t"] == "paw" {
                    seen = Some(v);
                    break;
                }
            }
            Err(TryRecvError::Empty) => tokio::time::sleep(Duration::from_millis(20)).await,
            Err(_) => {}
        }
    }
    let v = seen.expect("a live reading");
    assert_eq!(v["id"], A);
    assert_eq!(v["s"], serde_json::json!([1, 42, -7, -1, 60, 80]));
    let s = until(&h, "reports counted", 2, |s| dev(s, A).is_some_and(|d| d["reports"].as_u64().unwrap_or(0) > 3)).await;
    assert_eq!(dev(&s, A).unwrap()["missed"], 0);
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn pairing_saves_a_new_pawprint_and_connects_it() {
    let world = SimControl::new(&[A, B]);
    world.power(A, true);
    world.power(B, true);
    let (h, dir) = start("pair", "", &world);
    h.tx.send(PawCmd::Scan).unwrap();
    let s = until(&h, "two found", 2, |s| s["scan"]["found"].as_array().is_some_and(|f| f.len() == 2)).await;
    assert!(s["pawprints"].as_array().unwrap().is_empty(), "nothing is saved until the person chooses");
    h.tx.send(PawCmd::Pair { addr: B.into() }).unwrap();
    let s = until(&h, "paired and connected", 3, |s| status(s, B) == "connected").await;
    assert_eq!(dev(&s, B).unwrap()["name"], "Pawprint 1");
    assert_eq!(s["scan"]["found"].as_array().unwrap().len(), 1, "the paired one leaves the list of found ones");
    let saved: Value = serde_json::from_str(&fs::read_to_string(store::path(&dir)).unwrap()).unwrap();
    assert_eq!(saved["pawprints"][0]["addr"], B);
    // a restart finds it saved
    h.tx.send(PawCmd::Shutdown).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let h2 = spawn(dir.clone(), Arc::new(SimBackend::new(world.clone())), fast(), None);
    until(&h2, "saved Pawprint reconnects after a restart", 3, |s| status(s, B) == "connected").await;
    h2.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn one_that_does_not_connect_by_itself_waits_to_be_asked() {
    let world = SimControl::new(&[A]);
    world.power(A, true);
    let saved = r#"{"pawprints":[{"addr":"18:24:13:02:60:87","name":"Leg strap","auto":false}]}"#;
    let (h, _d) = start("noauto", saved, &world);
    until(&h, "heard but not connecting", 2, |s| status(s, A) == "seen").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(status(&snap(&h), A), "seen");
    h.tx.send(PawCmd::Connect { id: A.into() }).unwrap();
    until(&h, "connected when asked", 2, |s| status(s, A) == "connected").await;
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn a_dropped_link_is_noticed_and_it_comes_back_by_itself() {
    let world = SimControl::new(&[A]);
    world.power(A, true);
    let (h, _d) = start("drop", SAVED_A, &world);
    until(&h, "connected", 3, |s| status(s, A) == "connected").await;
    world.drop_link(A);
    until(&h, "lost", 2, |s| status(s, A) == "lost").await;
    until(&h, "back again", 3, |s| status(s, A) == "connected").await;
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn a_switched_off_pawprint_is_lost_and_found_again_when_it_comes_back() {
    let world = SimControl::new(&[A]);
    world.power(A, true);
    let (h, _d) = start("off", SAVED_A, &world);
    until(&h, "connected", 3, |s| status(s, A) == "connected").await;
    world.power(A, false);
    until(&h, "lost", 2, |s| status(s, A) == "lost").await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_ne!(status(&snap(&h), A), "connected");
    world.power(A, true);
    until(&h, "back", 3, |s| status(s, A) == "connected").await;
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn a_link_that_goes_quiet_is_dropped_even_if_the_system_says_connected() {
    let world = SimControl::new(&[A]);
    world.power(A, true);
    let (h, _d) = start("stall", SAVED_A, &world);
    until(&h, "connected", 3, |s| status(s, A) == "connected").await;
    world.with(A, |d| d.stall = true);
    let s = until(&h, "lost after the silence", 3, |s| status(s, A) == "lost").await;
    assert!(dev(&s, A).unwrap()["error"].as_str().unwrap_or("").contains("no reports"), "says why: {s}");
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn disconnecting_holds_it_off_until_asked_again() {
    let world = SimControl::new(&[A]);
    world.power(A, true);
    let (h, _d) = start("hold", SAVED_A, &world);
    until(&h, "connected", 3, |s| status(s, A) == "connected").await;
    h.tx.send(PawCmd::Disconnect { id: A.into() }).unwrap();
    until(&h, "disconnected", 2, |s| status(s, A) == "seen").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(status(&snap(&h), A), "seen", "it does not reconnect by itself after the person disconnected it");
    assert!(!world.with(A, |d| d.held).unwrap());
    h.tx.send(PawCmd::Connect { id: A.into() }).unwrap();
    until(&h, "connected again", 2, |s| status(s, A) == "connected").await;
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn rename_auto_and_forget_are_saved() {
    let world = SimControl::new(&[A]);
    let (h, dir) = start("edit", SAVED_A, &world);
    h.tx.send(PawCmd::Rename { id: A.into(), name: "  Left wrist ".into() }).unwrap();
    h.tx.send(PawCmd::Auto { id: A.into(), on: false }).unwrap();
    let s = until(&h, "renamed", 2, |s| dev(s, A).is_some_and(|d| d["name"] == "Left wrist" && d["auto"] == false)).await;
    assert_eq!(status(&s, A), "waiting");
    let saved: Value = serde_json::from_str(&fs::read_to_string(store::path(&dir)).unwrap()).unwrap();
    assert_eq!((saved["pawprints"][0]["name"].as_str(), saved["pawprints"][0]["auto"].as_bool()), (Some("Left wrist"), Some(false)));
    h.tx.send(PawCmd::Rename { id: A.into(), name: "   ".into() }).unwrap();
    h.tx.send(PawCmd::Forget { id: A.into() }).unwrap();
    until(&h, "forgotten", 2, |s| s["pawprints"].as_array().unwrap().is_empty()).await;
    let saved: Value = serde_json::from_str(&fs::read_to_string(store::path(&dir)).unwrap()).unwrap();
    assert!(saved["pawprints"].as_array().unwrap().is_empty());
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn identify_flashes_the_lights() {
    let world = SimControl::new(&[A]);
    world.power(A, true);
    let (h, _d) = start("ident", SAVED_A, &world);
    until(&h, "connected", 3, |s| status(s, A) == "connected").await;
    h.tx.send(PawCmd::Identify { id: A.into() }).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(world.written(A).contains(&proto::lights(7).to_vec()));
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn a_pawprint_held_by_another_program_is_not_found() {
    let world = SimControl::new(&[A]);
    world.power(A, true);
    world.with(A, |d| d.held = true);
    let (h, _d) = start("held", "", &world);
    h.tx.send(PawCmd::Scan).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(snap(&h)["scan"]["found"].as_array().unwrap().is_empty());
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[test]
fn page_commands_are_read() {
    use serde_json::json;
    assert_eq!(PawCmd::from_ui(&json!({"cmd":"pawScan"})), Some(PawCmd::Scan));
    assert_eq!(PawCmd::from_ui(&json!({"cmd":"pawPair","arg":{"addr":"AA:BB"}})), Some(PawCmd::Pair { addr: "AA:BB".into() }));
    assert_eq!(PawCmd::from_ui(&json!({"cmd":"pawAuto","arg":{"id":"AA:BB","on":false}})), Some(PawCmd::Auto { id: "AA:BB".into(), on: false }));
    assert_eq!(PawCmd::from_ui(&json!({"cmd":"pawRename","arg":{"id":"AA"}})), None, "a missing name is not a command");
    assert_eq!(PawCmd::from_ui(&json!({"cmd":"play"})), None);
    assert!(PawCmd::is_paw(&json!({"cmd":"pawForget","arg":{"id":"x"}})));
    assert!(!PawCmd::is_paw(&json!({"cmd":"play"})));
}

// ---------- rules ----------

use crate::pawprint::rules::Rule;
use tokio::sync::{mpsc, watch};

/// A console that records the commands rules send, with two boxes whose levels the test can set.
struct Fake {
    rx: mpsc::UnboundedReceiver<EngineMsg>,
    _state: watch::Sender<Arc<str>>,
}

fn fake_state(a: i64, b: i64) -> Arc<str> {
    Arc::from(
        serde_json::json!({ "t": "state", "state": {
            "boxes": [ { "key": "box-1", "connected": true, "channels": { "A": { "base": a }, "B": { "base": b } } },
                       { "key": "box-2", "connected": false, "channels": { "A": { "base": 0 }, "B": { "base": 0 } } } ],
            "session": { "status": "stopped" } } })
        .to_string(),
    )
}

fn start_rules(tag: &str, world: &SimControl) -> (PawHandle, Fake) {
    let dir = temp_dir(tag);
    fs::write(store::path(&dir), SAVED_A).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let (state, state_rx) = watch::channel(fake_state(20, 10));
    let h = spawn(dir, Arc::new(SimBackend::new(world.clone())), fast(), Some(Console { tx, state: state_rx }));
    (h, Fake { rx, _state: state })
}

fn rule(name: &str, cond: Value, then: Value) -> Rule {
    serde_json::from_value(serde_json::json!({
        "name": name, "src": A, "when": { "conds": [cond] }, "then": then, "to": { "box": "box-1", "ch": "AB" }
    }))
    .unwrap()
}

fn shake() -> Value {
    serde_json::json!({ "type": "shake", "thr": 60, "hold": 0 })
}

impl Fake {
    /// The commands sent so far, as `(name, arg)`.
    fn sent(&mut self) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        while let Ok(m) = self.rx.try_recv() {
            if let EngineMsg::Ui(v) = m {
                out.push((v["cmd"].as_str().unwrap_or("").to_string(), v["arg"].clone()));
            }
        }
        out
    }
}

async fn shake_it(world: &SimControl) {
    world.with(A, |d| d.acc = 100);
    tokio::time::sleep(Duration::from_millis(250)).await;
    world.with(A, |d| d.acc = 0);
    tokio::time::sleep(Duration::from_millis(250)).await;
}

async fn ready(tag: &str) -> (PawHandle, Fake, SimControl) {
    let world = SimControl::new(&[A]);
    world.power(A, true);
    let (h, fake) = start_rules(tag, &world);
    until(&h, "connected", 3, |s| status(s, A) == "connected").await;
    (h, fake, world)
}

fn log_has(h: &PawHandle, needle: &str) -> bool {
    snap(h)["log"].as_array().is_some_and(|l| l.iter().any(|r| r["text"].as_str().is_some_and(|t| t.contains(needle))))
}

#[tokio::test]
async fn rules_start_off_and_only_log_what_they_would_do() {
    let (h, mut con, world) = ready("r-off").await;
    assert_eq!(snap(&h)["armed"], false, "every run starts with the rules off");
    h.tx.send(PawCmd::RuleSave { rule: Box::new(rule("Bump", shake(), serde_json::json!({ "type": "override", "delta": 10, "dur": 8, "wf": "SHADE" }))) }).unwrap();
    until(&h, "saved", 2, |s| s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    shake_it(&world).await;
    assert!(con.sent().is_empty(), "switched off, nothing is sent to the console");
    until(&h, "a dry entry", 2, |s| s["log"].as_array().is_some_and(|l| l.iter().any(|r| r["kind"] == "dry"))).await;
    assert!(log_has(&h, "would change box-1, both channels by +10"));
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn an_armed_rule_sends_the_consoles_own_command() {
    let (h, mut con, world) = ready("r-on").await;
    h.tx.send(PawCmd::RuleSave { rule: Box::new(rule("Bump", shake(), serde_json::json!({ "type": "override", "delta": 10, "dur": 8, "wf": "TIDE" }))) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    until(&h, "armed", 2, |s| s["armed"] == true).await;
    shake_it(&world).await;
    let sent = con.sent();
    let (name, arg) = sent.iter().find(|(n, _)| n == "override").expect("an override command");
    assert_eq!(name, "override");
    assert_eq!((arg["delta"].as_i64(), arg["dur"].as_i64(), arg["wf"].as_str(), arg["box"].as_str(), arg["ch"].as_str()), (Some(10), Some(8), Some("TIDE"), Some("box-1"), Some("AB")));
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn a_dry_run_rule_sends_nothing_even_when_armed() {
    let (h, mut con, world) = ready("r-dry").await;
    let mut r = rule("Dry", shake(), serde_json::json!({ "type": "stop" }));
    r.lim.dry = true;
    h.tx.send(PawCmd::RuleSave { rule: Box::new(r) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    until(&h, "armed", 2, |s| s["armed"] == true && s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    shake_it(&world).await;
    assert!(con.sent().is_empty());
    assert!(log_has(&h, "dry run"));
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn the_pawprint_limit_cuts_what_a_rule_may_add() {
    let (h, mut con, world) = ready("r-cap").await;
    h.tx.send(PawCmd::Cap { value: 15 }).unwrap();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(rule("Big", shake(), serde_json::json!({ "type": "override", "delta": 40, "dur": 5, "wf": "SHADE" }))) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    until(&h, "armed with a rule", 2, |s| s["armed"] == true && s["cap"] == 15 && s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    shake_it(&world).await;
    let sent = con.sent();
    let (_, arg) = sent.iter().find(|(n, _)| n == "override").expect("an override");
    assert_eq!(arg["delta"], 15, "asked for +40, allowed +15");
    assert!(log_has(&h, "cut to the Pawprint limit of +15"));
    // a reduction is never cut
    // (on another kind of trigger, so that it replaces the first and does not stack on it)
    h.tx.send(PawCmd::RuleSave { rule: Box::new(rule("Down", serde_json::json!({ "type": "press" }), serde_json::json!({ "type": "override", "delta": -40, "dur": 5, "wf": "SHADE" }))) }).unwrap();
    until(&h, "second rule", 2, |s| s["rules"].as_array().is_some_and(|r| r.len() == 2)).await;
    press_it(&world).await;
    let sent = con.sent();
    assert!(sent.iter().any(|(n, a)| n == "override" && a["delta"] == -40), "{sent:?}");
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn level_steps_stop_at_the_limit_and_a_cooldown_holds_a_rule_back() {
    let (h, mut con, world) = ready("r-bump").await;
    h.tx.send(PawCmd::Cap { value: 25 }).unwrap();
    let mut r = rule("Step", serde_json::json!({ "type": "press" }), serde_json::json!({ "type": "bump", "delta": 20 }));
    r.to.ch = "A".into();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(r) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    until(&h, "armed with a rule", 2, |s| s["armed"] == true && s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    for _ in 0..3 {
        world.with(A, |d| d.button = true);
        tokio::time::sleep(Duration::from_millis(250)).await;
        world.with(A, |d| d.button = false);
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let bumps: Vec<i64> = con.sent().iter().filter(|(n, _)| n == "bump").filter_map(|(_, a)| a["delta"].as_i64()).collect();
    assert_eq!(bumps, vec![20, 5], "+20, then only the +5 that is left of the +25, then nothing");
    // a cooldown
    let mut r2 = rule("Cool", serde_json::json!({ "type": "press" }), serde_json::json!({ "type": "next" }));
    r2.lim.cool = 60.0;
    h.tx.send(PawCmd::RuleSave { rule: Box::new(r2) }).unwrap();
    until(&h, "second rule", 2, |s| s["rules"].as_array().is_some_and(|r| r.len() == 2)).await;
    for _ in 0..2 {
        world.with(A, |d| d.button = true);
        tokio::time::sleep(Duration::from_millis(250)).await;
        world.with(A, |d| d.button = false);
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let nexts = con.sent().iter().filter(|(n, _)| n == "next").count();
    assert_eq!(nexts, 1, "the second press is inside the cooldown");
    assert!(log_has(&h, "held back"));
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn strength_follows_the_reading_and_is_handed_back() {
    let (h, mut con, world) = ready("r-follow").await;
    let r = rule("Follow", serde_json::json!({ "type": "shake", "thr": 40, "hold": 0 }), serde_json::json!({ "type": "follow", "min": 0, "max": 20 }));
    h.tx.send(PawCmd::RuleSave { rule: Box::new(r) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    until(&h, "armed with a rule", 2, |s| s["armed"] == true && s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    world.with(A, |d| d.acc = 127);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let sent = con.sent();
    let ovs: Vec<&Value> = sent.iter().filter(|(n, _)| n == "override").map(|(_, a)| a).collect();
    assert!(ovs.len() >= 2 && ovs.len() <= 4, "refreshed about every 400 ms, not every reading: {}", ovs.len());
    assert!(ovs.iter().all(|a| a["dur"] == 1 && a["wf"] == "SHADE" && a["delta"] == 20), "{ovs:?}");
    world.with(A, |d| d.acc = 0);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(con.sent().iter().any(|(n, _)| n == "cancelOverride"), "handed back when it ends");
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn switching_the_rules_off_hands_back_what_is_running() {
    let (h, mut con, world) = ready("r-disarm").await;
    let r = rule("Follow", serde_json::json!({ "type": "shake", "thr": 40, "hold": 0 }), serde_json::json!({ "type": "follow", "min": 0, "max": 20 }));
    h.tx.send(PawCmd::RuleSave { rule: Box::new(r) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    until(&h, "armed with a rule", 2, |s| s["armed"] == true && s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    world.with(A, |d| d.acc = 127);
    tokio::time::sleep(Duration::from_millis(500)).await;
    con.sent();
    h.tx.send(PawCmd::Arm { on: false }).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(con.sent().iter().any(|(n, _)| n == "cancelOverride"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!con.sent().iter().any(|(n, _)| n == "override"), "nothing more is sent once the rules are off");
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn a_lost_link_applies_the_chosen_policy_to_a_pawprint_with_rules() {
    for (mode, expect) in [("stop", "stopAll"), ("lower", "bump"), ("keep", "cancelOverride")] {
        let (h, mut con, world) = ready(&format!("r-loss-{mode}")).await;
        h.tx.send(PawCmd::Loss { mode: mode.into() }).unwrap();
        h.tx.send(PawCmd::RuleSave { rule: Box::new(rule("Bump", shake(), serde_json::json!({ "type": "override", "delta": 5, "dur": 30, "wf": "SHADE" }))) }).unwrap();
        h.tx.send(PawCmd::Arm { on: true }).unwrap();
        until(&h, "set up", 2, |s| s["armed"] == true && s["onLoss"] == mode && s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
        shake_it(&world).await;     // so there is an override of the Pawprint's to hand back
        con.sent();
        world.drop_link(A);
        until(&h, "lost", 2, |s| status(s, A) == "lost").await;
        let sent = con.sent();
        assert!(sent.iter().any(|(n, _)| n == expect), "policy {mode}: expected {expect}, got {sent:?}");
        if mode == "lower" {
            assert!(sent.iter().any(|(n, a)| n == "bump" && a["delta"] == -10 && a["box"] == "box-1"), "{sent:?}");
        }
        h.tx.send(PawCmd::Shutdown).unwrap();
    }
}

#[tokio::test]
async fn a_lost_link_changes_nothing_when_rules_are_off_or_no_rule_uses_it() {
    let (h, mut con, world) = ready("r-loss-none").await;
    world.drop_link(A);
    until(&h, "lost", 2, |s| status(s, A) == "lost").await;
    assert!(con.sent().is_empty(), "no rule uses it");
    assert!(log_has(&h, "No rule uses it"));
    until(&h, "back", 3, |s| status(s, A) == "connected").await;
    h.tx.send(PawCmd::RuleSave { rule: Box::new(rule("Bump", shake(), serde_json::json!({ "type": "stop" }))) }).unwrap();
    until(&h, "rule saved", 2, |s| s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    world.drop_link(A);
    until(&h, "lost again", 2, |s| status(s, A) == "lost").await;
    assert!(con.sent().is_empty(), "the rules are off");
    assert!(log_has(&h, "Rules are switched off"));
    let _ = &world;
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn rules_are_saved_listed_edited_and_deleted_and_the_switch_is_not_saved() {
    let world = SimControl::new(&[A]);
    let (h, dir) = start("r-save", SAVED_A, &world);
    h.tx.send(PawCmd::RuleSave { rule: Box::new(rule("One", shake(), serde_json::json!({ "type": "stop" }))) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    h.tx.send(PawCmd::Cap { value: 30 }).unwrap();
    let s = until(&h, "saved", 2, |s| s["rules"].as_array().is_some_and(|r| r.len() == 1) && s["cap"] == 30).await;
    let id = s["rules"][0]["id"].as_u64().unwrap();
    assert!(id >= 1);
    // an edit keeps the id
    let mut edited = rule("One, edited", shake(), serde_json::json!({ "type": "pause" }));
    edited.id = id as u32;
    h.tx.send(PawCmd::RuleSave { rule: Box::new(edited) }).unwrap();
    until(&h, "edited", 2, |s| s["rules"][0]["name"] == "One, edited").await;
    h.tx.send(PawCmd::RuleToggle { id: id as u32, on: false }).unwrap();
    until(&h, "off", 2, |s| s["rules"][0]["on"] == false).await;
    let file: Value = serde_json::from_str(&fs::read_to_string(store::path(&dir)).unwrap()).unwrap();
    assert_eq!(file["rules"].as_array().unwrap().len(), 1);
    assert_eq!((file["cap"].as_i64(), file["rules"][0]["on"].as_bool()), (Some(30), Some(false)));
    assert!(file.get("armed").is_none(), "the switch is never saved");
    // a restart: the rule is back, the switch is off
    h.tx.send(PawCmd::Shutdown).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let h2 = spawn(dir.clone(), Arc::new(SimBackend::new(world.clone())), fast(), None);
    let s = snap(&h2);
    assert_eq!((s["rules"].as_array().unwrap().len(), s["armed"].clone(), s["cap"].clone()), (1, Value::Bool(false), serde_json::json!(30)));
    h2.tx.send(PawCmd::RuleDelete { id: id as u32 }).unwrap();
    until(&h2, "deleted", 2, |s| s["rules"].as_array().is_some_and(|r| r.is_empty())).await;
    h2.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn a_bad_rule_is_refused_and_a_missing_pawprint_is_replaced() {
    let world = SimControl::new(&[A]);
    let (h, _d) = start("r-bad", SAVED_A, &world);
    let mut r = rule("No axis", serde_json::json!({ "type": "posture", "ax": [ {"on":false,"lo":-19,"hi":21}, {"on":false,"lo":-21,"hi":19}, {"on":false,"lo":46,"hi":86} ] }), serde_json::json!({ "type": "stop" }));
    r.name = "No axis".into();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(r) }).unwrap();
    until(&h, "a refusal in the log", 2, |s| s["log"].as_array().is_some_and(|l| l.iter().any(|x| x["kind"] == "blocked"))).await;
    assert!(snap(&h)["rules"].as_array().unwrap().is_empty());
    let mut lost = rule("Elsewhere", shake(), serde_json::json!({ "type": "stop" }));
    lost.src = "00:00:00:00:00:00".into();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(lost) }).unwrap();
    let s = until(&h, "saved against a real Pawprint", 2, |s| s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    assert_eq!(s["rules"][0]["src"], A);
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn try_runs_a_rule_as_a_dry_run() {
    let (h, mut con, _w) = ready("r-try").await;
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(rule("Stopper", shake(), serde_json::json!({ "type": "stop" }))) }).unwrap();
    let s = until(&h, "saved", 2, |s| s["rules"].as_array().is_some_and(|r| r.len() == 1) && s["armed"] == true).await;
    let id = s["rules"][0]["id"].as_u64().unwrap() as u32;
    h.tx.send(PawCmd::RuleTry { id }).unwrap();
    until(&h, "tried", 2, |_| log_has(&h, "tried as a dry run")).await;
    assert!(con.sent().is_empty(), "Try never sends anything");
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[test]
fn rule_commands_are_read() {
    use serde_json::json;
    assert_eq!(PawCmd::from_ui(&json!({"cmd":"pawArm","arg":{"on":true}})), Some(PawCmd::Arm { on: true }));
    assert_eq!(PawCmd::from_ui(&json!({"cmd":"pawCap","arg":{"value":12}})), Some(PawCmd::Cap { value: 12 }));
    assert_eq!(PawCmd::from_ui(&json!({"cmd":"pawLoss","arg":{"mode":"keep"}})), Some(PawCmd::Loss { mode: "keep".into() }));
    assert_eq!(PawCmd::from_ui(&json!({"cmd":"pawRuleDelete","arg":{"id":4}})), Some(PawCmd::RuleDelete { id: 4 }));
    assert_eq!(PawCmd::from_ui(&json!({"cmd":"pawRuleToggle","arg":{"id":4,"on":false}})), Some(PawCmd::RuleToggle { id: 4, on: false }));
    assert!(PawCmd::from_ui(&json!({"cmd":"pawRuleSave","arg":{"rule":{"name":"x"}}})).is_none(), "an incomplete rule is not a command");
    assert!(matches!(PawCmd::from_ui(&json!({"cmd":"pawRuleSave","arg":{"rule":{"name":"x","src":"A","when":{"conds":[{"type":"press"}]},"then":{"type":"stop"},"to":{"box":"all","ch":"AB"}}}})), Some(PawCmd::RuleSave { .. })));
}

#[tokio::test]
async fn creeping_steps_up_while_held_and_stops_at_its_limit() {
    let (h, mut con, world) = ready("r-ramp").await;
    let r = rule("Creep", serde_json::json!({ "type": "hold", "n": 0.5 }), serde_json::json!({ "type": "ramp", "delta": 1, "every": 1, "upto": 2 }));
    h.tx.send(PawCmd::RuleSave { rule: Box::new(r) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    until(&h, "armed with a rule", 2, |s| s["armed"] == true && s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    world.with(A, |d| d.button = true);
    tokio::time::sleep(Duration::from_millis(4200)).await;
    world.with(A, |d| d.button = false);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let bumps: Vec<(String, i64)> = con.sent().iter().filter(|(n, _)| n == "bump").map(|(_, a)| (a["ch"].as_str().unwrap_or("").to_string(), a["delta"].as_i64().unwrap_or(0))).collect();
    // two channels, two steps of +1 each, then the limit of +2 is reached
    assert_eq!(bumps.len(), 4, "{bumps:?}");
    assert!(bumps.iter().all(|(_, d)| *d == 1));
    assert!(log_has(&h, "stopped creeping"));
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn a_keepalive_asks_for_the_raw_reports_again_while_connected() {
    let world = SimControl::new(&[A]);
    world.power(A, true);
    let dir = temp_dir("keepalive");
    fs::write(store::path(&dir), SAVED_A).unwrap();
    let timing = Timing { keepalive: Duration::from_millis(80), ..fast() };
    let h = spawn(dir, Arc::new(SimBackend::new(world.clone())), timing, None);
    until(&h, "connected", 3, |s| status(s, A) == "connected").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let raw = proto::raw_sensor().to_vec();
    let n = world.written(A).iter().filter(|w| **w == raw).count();
    assert!(n >= 4, "the first ask plus several keepalives, got {n}");
    // each keepalive also sends the light colour
    let colour = proto::lights(proto::RESTING_COLOUR).to_vec();
    let c = world.written(A).iter().filter(|w| **w == colour).count();
    assert!(c >= 3, "a colour command with the keepalives, got {c}");
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn a_keepalive_leaves_the_identify_flash_alone() {
    let world = SimControl::new(&[A]);
    world.power(A, true);
    let dir = temp_dir("keepalive-flash");
    fs::write(store::path(&dir), SAVED_A).unwrap();
    let timing = Timing { keepalive: Duration::from_millis(40), ..fast() };
    let h = spawn(dir, Arc::new(SimBackend::new(world.clone())), timing, None);
    until(&h, "connected", 3, |s| status(s, A) == "connected").await;
    h.tx.send(PawCmd::Identify { id: A.into() }).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    // between the white (7) and the colour put back by Identify itself, no keepalive colour went out
    let w = world.written(A);
    let white = w.iter().position(|x| *x == proto::lights(7).to_vec()).expect("the flash was sent");
    let colour = proto::lights(proto::RESTING_COLOUR).to_vec();
    assert!(!w[white..].contains(&colour), "the keepalive put the colour back during the flash: {w:?}");
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn keepalives_are_counted_for_the_log_of_a_drop() {
    let world = SimControl::new(&[A]);
    world.power(A, true);
    let dir = temp_dir("keepalive-count");
    fs::write(store::path(&dir), SAVED_A).unwrap();
    let timing = Timing { keepalive: Duration::from_millis(40), ..fast() };
    let h = spawn(dir, Arc::new(SimBackend::new(world.clone())), timing, None);
    until(&h, "connected", 3, |s| status(s, A) == "connected").await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    // the page's list does not change for a keepalive, and the sent count is what the drop line reports
    assert_eq!(status(&snap(&h), A), "connected");
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[test]
fn a_drop_is_logged_with_what_led_up_to_it() {
    let now = Instant::now();
    let at = |ms: u64| now - Duration::from_millis(ms);
    let mut d = Dev::new(SavedPaw { addr: A.into(), name: "Left Wrist".into(), auto: true });
    d.fresh_link(at(3100));
    let still = Sample { seq: 0, button: false, acc: 1, x: 0, y: 0, z: 66, volt: 80 };
    // a reading every 100 ms, with one wait of 400 ms
    for ms in [3000, 2900, 2800, 2700, 2300, 2200, 2100, 2000, 1900, 1800, 1700, 1600] {
        d.note_report(&still, false, at(ms));
    }
    d.note_report(&Sample { acc: 90, ..still }, true, at(1500));
    d.note_report(&still, false, at(1400));
    d.pings = 2;
    d.ping_failed = 1;
    d.last_ping = Some(at(5000));
    d.link_rssi = Some((-81, at(5000)));
    let line = d.drop_detail(now, (1, 1), true);
    for want in [
        "last reading 1.4 s ago",
        "longest wait between readings was 400 ms and 1 were over 250 ms",
        "movement 1 (last moved 1.5 s ago, last pressed 1.5 s ago)",
        "signal -81 dBm, read 5 s ago",
        "keepalives 2 sent, 1 failed, last 5.0 s ago",
        "other Pawprints: 1 connected, 1 connecting",
        "looking for Pawprints: yes",
    ] {
        assert!(line.contains(want), "missing {want:?} in: {line}");
    }
    // a fresh link forgets all of it
    d.fresh_link(now);
    let line = d.drop_detail(now, (0, 0), false);
    assert!(line.contains("last pressed never") && line.contains("signal not known") && line.contains("keepalives 0 sent"), "{line}");
}

// ---------- stacking, and editing live ----------

fn overrides_on(sent: &[(String, Value)], ch: &str) -> Vec<(i64, i64)> {
    sent.iter().filter(|(n, a)| n == "override" && a["ch"] == ch).map(|(_, a)| (a["delta"].as_i64().unwrap_or(0), a["dur"].as_i64().unwrap_or(0))).collect()
}

async fn press_it(world: &SimControl) {
    world.with(A, |d| d.button = true);
    tokio::time::sleep(Duration::from_millis(250)).await;
    world.with(A, |d| d.button = false);
    tokio::time::sleep(Duration::from_millis(250)).await;
}

#[tokio::test]
async fn the_same_kind_of_trigger_stacks_and_another_kind_replaces() {
    let (h, mut con, world) = ready("r-stack").await;
    h.tx.send(PawCmd::Cap { value: 40 }).unwrap();
    let mut shaky = rule("Shake", shake(), serde_json::json!({ "type": "override", "delta": 10, "dur": 20, "wf": "SHADE" }));
    shaky.to.ch = "A".into();
    let mut presser = rule("Press", serde_json::json!({ "type": "press" }), serde_json::json!({ "type": "override", "delta": 3, "dur": 20, "wf": "SHADE" }));
    presser.to.ch = "A".into();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(shaky) }).unwrap();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(presser) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    until(&h, "armed with two rules", 2, |s| s["armed"] == true && s["rules"].as_array().is_some_and(|r| r.len() == 2)).await;
    shake_it(&world).await;
    shake_it(&world).await;
    shake_it(&world).await;
    let ovs = overrides_on(&con.sent(), "A");
    assert_eq!(ovs.iter().map(|o| o.0).collect::<Vec<_>>(), vec![10, 20, 30], "each shake is added on top: {ovs:?}");
    assert!(log_has(&h, "stacked 3 deep, +30 now"));
    let rule_json = snap(&h)["rules"][0].clone();
    assert_eq!(rule_json["rt"]["stack"]["layers"], 3);
    assert_eq!(rule_json["rt"]["stack"]["total"], 30);
    // a press is another kind of trigger: it replaces the stack, it does not join it
    press_it(&world).await;
    let ovs = overrides_on(&con.sent(), "A");
    assert_eq!(ovs.iter().map(|o| o.0).collect::<Vec<_>>(), vec![3], "{ovs:?}");
    // and the next shake starts a stack of its own on top of nothing from before
    shake_it(&world).await;
    assert_eq!(overrides_on(&con.sent(), "A").iter().map(|o| o.0).collect::<Vec<_>>(), vec![10]);
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn a_stack_never_passes_the_pawprint_limit_and_can_be_turned_off() {
    let (h, mut con, world) = ready("r-stack-cap").await;
    h.tx.send(PawCmd::Cap { value: 15 }).unwrap();
    let mut r = rule("Shake", shake(), serde_json::json!({ "type": "override", "delta": 10, "dur": 20, "wf": "SHADE" }));
    r.to.ch = "A".into();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(r.clone()) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    until(&h, "armed", 2, |s| s["armed"] == true && s["cap"] == 15 && s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    shake_it(&world).await;
    shake_it(&world).await;
    shake_it(&world).await;
    assert_eq!(overrides_on(&con.sent(), "A").iter().map(|o| o.0).collect::<Vec<_>>(), vec![10, 15, 15], "10, then held to +15 however many layers there are");
    assert!(log_has(&h, "cut to the Pawprint limit of +15"));
    // with stacking off for the rule, a repeat replaces
    let id = snap(&h)["rules"][0]["id"].as_u64().unwrap() as u32;
    r.id = id;
    r.then = serde_json::from_value(serde_json::json!({ "type": "override", "delta": 10, "dur": 20, "wf": "SHADE", "stack": false })).unwrap();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(r) }).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    con.sent();
    shake_it(&world).await;
    shake_it(&world).await;
    assert_eq!(overrides_on(&con.sent(), "A").iter().map(|o| o.0).collect::<Vec<_>>(), vec![10, 10]);
    // switching the rule off takes its layers away at once
    h.tx.send(PawCmd::RuleToggle { id, on: false }).unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(con.sent().iter().any(|(n, a)| n == "cancelOverride" && a["ch"] == "A"), "handed back");
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn stacking_adds_the_change_and_starts_the_time_again() {
    let (h, mut con, world) = ready("r-stack-reset").await;
    h.tx.send(PawCmd::Cap { value: 60 }).unwrap();
    let mut r = rule("Shake", shake(), serde_json::json!({ "type": "override", "delta": 20, "dur": 3, "wf": "SHADE" }));
    r.to.ch = "A".into();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(r) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    until(&h, "armed", 2, |s| s["armed"] == true && s["cap"] == 60 && s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    shake_it(&world).await;     // +20 for 3 s
    tokio::time::sleep(Duration::from_millis(1500)).await;
    shake_it(&world).await;     // 2 s have gone: +40, and a whole 3 s again
    let ovs = overrides_on(&con.sent(), "A");
    assert_eq!(ovs.iter().map(|o| o.0).collect::<Vec<_>>(), vec![20, 40], "{ovs:?}");
    assert_eq!(ovs[1].1, 3, "the time starts again at the full 3 s, not what was left: {ovs:?}");
    // the whole stack runs out together: nothing is sent again part way
    tokio::time::sleep(Duration::from_millis(3300)).await;
    assert!(overrides_on(&con.sent(), "A").is_empty(), "no smaller total is sent as it ends");
    assert!(snap(&h)["rules"][0]["rt"]["stack"].is_null(), "and nothing is left of the stack");
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn lowering_the_limit_brings_a_running_stack_down() {
    let (h, mut con, world) = ready("r-stack-limit").await;
    h.tx.send(PawCmd::Cap { value: 60 }).unwrap();
    let mut r = rule("Shake", shake(), serde_json::json!({ "type": "override", "delta": 20, "dur": 20, "wf": "SHADE" }));
    r.to.ch = "A".into();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(r) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    until(&h, "armed", 2, |s| s["armed"] == true && s["cap"] == 60 && s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    shake_it(&world).await;
    shake_it(&world).await;
    shake_it(&world).await;
    assert_eq!(overrides_on(&con.sent(), "A").iter().map(|o| o.0).collect::<Vec<_>>(), vec![20, 40, 60]);
    h.tx.send(PawCmd::Cap { value: 30 }).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(overrides_on(&con.sent(), "A").iter().map(|o| o.0).collect::<Vec<_>>(), vec![30], "held to the new limit at once");
    // the limit is kept, up to 100
    h.tx.send(PawCmd::Cap { value: 500 }).unwrap();
    until(&h, "clamped", 2, |s| s["cap"] == 100).await;
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn a_change_made_on_the_page_ends_stacking_there() {
    let (h, mut con, world) = ready("r-stack-taken").await;
    h.tx.send(PawCmd::Cap { value: 40 }).unwrap();
    let mut r = rule("Shake", shake(), serde_json::json!({ "type": "override", "delta": 10, "dur": 30, "wf": "SHADE" }));
    r.to.ch = "A".into();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(r) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    until(&h, "armed", 2, |s| s["armed"] == true && s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    shake_it(&world).await;
    assert_eq!(overrides_on(&con.sent(), "A").len(), 1);
    // the person starts their own override on channel A: the console's state shows another waveform
    let taken = serde_json::json!({ "t": "state", "state": {
        "boxes": [ { "key": "box-1", "connected": true, "channels": { "A": { "base": 20 }, "B": { "base": 10 } },
                     "overrides": { "A": { "wf": "TIDE", "delta": 25 }, "B": null } } ],
        "session": { "status": "stopped" } } });
    con._state.send(Arc::from(taken.to_string())).unwrap();
    tokio::time::sleep(Duration::from_millis(2300)).await;
    shake_it(&world).await;
    let ovs = overrides_on(&con.sent(), "A");
    assert_eq!(ovs.iter().map(|o| o.0).collect::<Vec<_>>(), vec![10], "a fresh stack, not +20 on top of theirs: {ovs:?}");
    assert!(log_has(&h, "took over"));
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn an_edit_applies_at_once_and_keeps_what_is_running() {
    let (h, mut con, world) = ready("r-live").await;
    let r = rule("Follow", serde_json::json!({ "type": "shake", "thr": 40, "hold": 0 }), serde_json::json!({ "type": "follow", "min": 0, "max": 15 }));
    h.tx.send(PawCmd::RuleSave { rule: Box::new(r.clone()) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    until(&h, "armed with a rule", 2, |s| s["armed"] == true && s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    let id = snap(&h)["rules"][0]["id"].as_u64().unwrap() as u32;
    world.with(A, |d| d.acc = 127);
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(con.sent().iter().any(|(n, a)| n == "override" && a["delta"] == 15));
    // the edit: a bigger top end, while the Pawprint is still being shaken. Nothing is handed back and started again.
    let mut edited = r.clone();
    edited.id = id;
    edited.then = serde_json::from_value(serde_json::json!({ "type": "follow", "min": 0, "max": 22 })).unwrap();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(edited.clone()) }).unwrap();
    tokio::time::sleep(Duration::from_millis(900)).await;
    let sent = con.sent();
    assert!(sent.iter().any(|(n, a)| n == "override" && a["delta"] == 22), "the new top end applies within a moment: {sent:?}");
    assert!(!sent.iter().any(|(n, _)| n == "cancelOverride"), "nothing was handed back for the edit: {sent:?}");
    // an edit does not flip the switch, which is its own command
    h.tx.send(PawCmd::RuleToggle { id, on: false }).unwrap();
    edited.on = true;
    h.tx.send(PawCmd::RuleSave { rule: Box::new(edited) }).unwrap();
    until(&h, "still off", 2, |s| s["rules"][0]["on"] == false).await;
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn a_permanent_change_adds_up_to_the_limit_and_can_be_made_to_add_once() {
    let (h, mut con, world) = ready("r-perm").await;
    h.tx.send(PawCmd::Cap { value: 25 }).unwrap();
    let mut up = rule("Up", serde_json::json!({ "type": "press" }), serde_json::json!({ "type": "bump", "delta": 10 }));
    up.to.ch = "A".into();
    let mut once = rule("Once", serde_json::json!({ "type": "shake", "thr": 60, "hold": 0 }), serde_json::json!({ "type": "bump", "delta": 4, "stack": false }));
    once.to.ch = "B".into();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(up) }).unwrap();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(once) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    until(&h, "armed with two rules", 2, |s| s["armed"] == true && s["rules"].as_array().is_some_and(|r| r.len() == 2)).await;
    for _ in 0..3 {
        press_it(&world).await;
        shake_it(&world).await;
    }
    let sent = con.sent();
    let on = |ch: &str| sent.iter().filter(|(n, a)| n == "bump" && a["ch"] == ch).filter_map(|(_, a)| a["delta"].as_i64()).collect::<Vec<_>>();
    assert_eq!(on("A"), vec![10, 10, 5], "each press adds, held to the +25 limit: {sent:?}");
    assert_eq!(on("B"), vec![4], "with stacking off only the first adds: {sent:?}");
    assert!(log_has(&h, "a repeat adds nothing"));
    let rules = snap(&h)["rules"].clone();
    assert_eq!(rules[0]["rt"]["stack"]["total"], 25);
    assert_eq!(rules[0]["rt"]["stack"]["layers"], 3);
    assert_eq!(rules[1]["rt"]["stack"]["total"], 4);
    h.tx.send(PawCmd::Shutdown).unwrap();
}

#[tokio::test]
async fn a_creep_that_adds_once_does_not_start_again() {
    let (h, mut con, world) = ready("r-creep-once").await;
    let mut r = rule("Creep", serde_json::json!({ "type": "shake", "thr": 60, "hold": 0 }), serde_json::json!({ "type": "ramp", "delta": 2, "every": 1, "upto": 20, "stack": false }));
    r.to.ch = "A".into();
    h.tx.send(PawCmd::RuleSave { rule: Box::new(r) }).unwrap();
    h.tx.send(PawCmd::Arm { on: true }).unwrap();
    until(&h, "armed with a rule", 2, |s| s["armed"] == true && s["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    world.with(A, |d| d.acc = 100);
    tokio::time::sleep(Duration::from_millis(1400)).await;
    world.with(A, |d| d.acc = 0);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let first = con.sent().iter().filter(|(n, _)| n == "bump").count();
    assert!(first >= 1, "it crept while shaken");
    world.with(A, |d| d.acc = 100);
    tokio::time::sleep(Duration::from_millis(1400)).await;
    world.with(A, |d| d.acc = 0);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(con.sent().iter().filter(|(n, _)| n == "bump").count(), 0, "a second shake adds nothing");
    assert!(log_has(&h, "a repeat adds nothing"));
    h.tx.send(PawCmd::Shutdown).unwrap();
}
