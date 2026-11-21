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
    (spawn(dir.clone(), Arc::new(SimBackend::new(world.clone())), fast()), dir)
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
    let h2 = spawn(dir.clone(), Arc::new(SimBackend::new(world.clone())), fast());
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
