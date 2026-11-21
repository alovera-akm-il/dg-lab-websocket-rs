//! The Pawprints through the real page socket: the page pairs one, sees its live readings, and a saved one connects by itself when it
//! switches on. A simulated Pawprint stands in for the hardware; everything else is the real server.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use dg_lab_websocket_rs::{
    config::ConfigDir,
    controller,
    engine::{self, Engine, Pairing},
    pawprint::{
        manager::{self, Console, Timing},
        sim::{SimBackend, SimControl},
    },
    relay::{Relay, RelayConfig},
    sim as app_sim,
    store::{Library, load_workspace},
    web::{self, AppState},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::mpsc,
    time::{Instant, timeout},
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const A: &str = "18:24:13:02:60:87";
const B: &str = "18:24:13:02:5F:C1";

async fn start(world: &SimControl, saved: &str) -> SocketAddr {
    let dir = ConfigDir { path: std::env::temp_dir().join(format!("dgl-paw-e2e-{}-{}", std::process::id(), rand::random::<u32>())) };
    dir.ensure().unwrap();
    if !saved.is_empty() {
        std::fs::write(dir.path.join("pawprints.json"), saved).unwrap();
    }
    let cfg = dir.load_config();
    let (library, _) = Library::load(&dir, &cfg.library);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let pairing = Pairing { ws_base: format!("ws://127.0.0.1:{}/v4", addr.port()), iface: "test0".into(), ip: "127.0.0.1".into() };
    let (state, handle, rx) = Engine::new(cfg.clone(), cfg, dir.clone(), library, &load_workspace(&dir), pairing, out_tx, std::time::Instant::now());
    engine::spawn(state, rx);
    tokio::spawn(controller::run(format!("ws://127.0.0.1:{}/v4", addr.port()), handle.tx.clone(), out_rx));
    let timing = Timing {
        watch_every: Duration::from_millis(40),
        scan_secs: 0.0,
        connect_timeout: Duration::from_secs(1),
        after_first_command: Duration::from_millis(5),
        silence: Duration::from_millis(150),
        dead: Duration::from_millis(600),
        publish_every: Duration::from_millis(15),
        keepalive: Duration::from_secs(60),
        recover_every: Duration::from_millis(40),
    };
    let paw = manager::spawn(dir, Arc::new(SimBackend::new(world.clone())), timing, Some(Console { tx: handle.tx.clone(), state: handle.latest.clone() }));
    let app = web::router(AppState { relay: Relay::new(RelayConfig::default()), engine: handle, paw: Some(paw) });
    tokio::spawn(async move { axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap() });
    addr
}

struct Page {
    ws: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    list: Value,
    state: Value,
    saw_state: bool,
    last_reading: Option<Value>,
}

impl Page {
    async fn open(addr: SocketAddr) -> Self {
        let (ws, _) = connect_async(format!("ws://{addr}/ui/ws")).await.unwrap();
        Page { ws, list: Value::Null, state: Value::Null, saw_state: false, last_reading: None }
    }

    async fn cmd(&mut self, cmd: &str, arg: Value) {
        self.ws.send(Message::text(json!({ "cmd": cmd, "arg": arg }).to_string())).await.unwrap();
    }

    /// Reads the feed until `pred` holds for the latest Pawprint list.
    async fn until(&mut self, what: &str, pred: impl Fn(&Page) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if pred(self) {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let msg = timeout(left, self.ws.next()).await.unwrap_or_else(|_| panic!("timed out waiting for: {what}\nlast list: {}", self.list));
            if let Some(Ok(Message::Text(t))) = msg {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                match v["t"].as_str() {
                    Some("pawprints") => self.list = v,
                    Some("state") => {
                        self.saw_state = true;
                        self.state = v["state"].clone();
                    }
                    Some("paw") => self.last_reading = Some(v),
                    _ => {}
                }
            }
        }
    }

    fn status(&self, id: &str) -> String {
        self.list["pawprints"].as_array().and_then(|l| l.iter().find(|d| d["id"] == id)).and_then(|d| d["status"].as_str()).unwrap_or("none").to_string()
    }
}

#[tokio::test]
async fn the_page_pairs_a_pawprint_and_sees_it_live() {
    let world = SimControl::new(&[A]);
    world.power(A, true);
    world.with(A, |d| d.acc = 77);
    let addr = start(&world, "").await;
    let mut page = Page::open(addr).await;
    // the first messages: the console's own state, and the Pawprint list (empty)
    page.until("the list and the console state", |p| p.saw_state && p.list["t"] == "pawprints").await;
    assert_eq!(page.list["backend"], "simulator");
    assert!(page.list["pawprints"].as_array().unwrap().is_empty());

    page.cmd("pawScan", Value::Null).await;
    page.until("one found", |p| p.list["scan"]["found"].as_array().is_some_and(|f| f.len() == 1)).await;
    assert_eq!(page.list["scan"]["found"][0]["addr"], A);

    page.cmd("pawPair", json!({ "addr": A })).await;
    page.until("connected", |p| p.status(A) == "connected").await;
    page.until("a live reading", |p| p.last_reading.is_some()).await;
    let r = page.last_reading.clone().unwrap();
    assert_eq!(r["id"], A);
    assert_eq!(r["s"][1], 77, "the movement the Pawprint reported");

    // a page that opens later gets the list at once
    let mut late = Page::open(addr).await;
    late.until("the list at once", |p| p.status(A) == "connected").await;

    page.cmd("pawRename", json!({ "id": A, "name": "Left wrist" })).await;
    page.until("renamed", |p| p.list["pawprints"][0]["name"] == "Left wrist").await;
}

#[tokio::test]
async fn a_saved_pawprint_connects_by_itself_and_the_page_is_told() {
    let world = SimControl::new(&[B]);
    let addr = start(&world, r#"{"pawprints":[{"addr":"18:24:13:02:5F:C1","name":"Leg strap","auto":true}]}"#).await;
    let mut page = Page::open(addr).await;
    page.until("listed as waiting", |p| p.status(B) == "waiting").await;
    world.power(B, true);
    page.until("connected by itself", |p| p.status(B) == "connected").await;
    world.drop_link(B);
    page.until("lost", |p| p.status(B) == "lost").await;
    page.until("back", |p| p.status(B) == "connected").await;
}

#[tokio::test]
async fn a_pawprint_command_does_not_reach_the_console_engine() {
    // the console's own commands still work beside the Pawprint ones
    let world = SimControl::new(&[]);
    let addr = start(&world, "").await;
    let mut page = Page::open(addr).await;
    page.until("started", |p| p.saw_state).await;
    page.cmd("pawNonsense", Value::Null).await;
    page.cmd("stopAll", json!({})).await;
    page.cmd("pawScan", Value::Null).await;
    page.until("still answering", |p| p.list["t"] == "pawprints").await;
}

#[tokio::test]
async fn a_rule_drives_a_real_override_on_a_simulated_box() {
    // the whole chain: a simulated Pawprint is shaken, the rule fires, the console's own override command runs, and the box gets it
    let world = SimControl::new(&[A]);
    world.power(A, true);
    let addr = start(&world, r#"{"pawprints":[{"addr":"18:24:13:02:60:87","name":"Leg strap","auto":true}]}"#).await;
    let mut page = Page::open(addr).await;
    page.until("a controller id", |p| p.state["pairing"]["controllerId"].as_str().is_some_and(|t| !t.is_empty())).await;
    let tid = page.state["pairing"]["controllerId"].as_str().unwrap().to_string();
    let (_app, _task) = app_sim::spawn(format!("ws://{addr}/v4?tid={tid}"));
    page.until("the box connected", |p| p.state["boxes"][0]["connected"] == true).await;
    page.until("the Pawprint connected", |p| p.status(A) == "connected").await;

    // a rule: shake hard, add 12 to both channels of box 1 for 6 s
    let rule = json!({ "name": "Shake bump", "src": A, "when": { "conds": [ { "type": "shake", "thr": 60, "hold": 0 } ] },
        "then": { "type": "override", "delta": 12, "dur": 6, "wf": "SHADE" }, "to": { "box": "box-1", "ch": "AB" } });
    page.cmd("pawRuleSave", json!({ "rule": rule })).await;
    page.until("the rule is listed", |p| p.list["rules"].as_array().is_some_and(|r| r.len() == 1)).await;
    assert_eq!(page.list["armed"], false);

    // rules are off: a shake changes nothing
    world.with(A, |d| d.acc = 100);
    tokio::time::sleep(Duration::from_millis(600)).await;
    world.with(A, |d| d.acc = 0);
    tokio::time::sleep(Duration::from_millis(300)).await;
    page.until("quiet", |p| p.list["log"].as_array().is_some_and(|l| !l.is_empty())).await;
    assert!(page.state["overrides"]["A"].is_null() || page.state["overrides"]["A"]["phase"] != "active", "nothing sent while the rules are off: {}", page.state["overrides"]);

    // switched on: the same shake runs a real override
    page.cmd("pawArm", json!({ "on": true })).await;
    page.until("armed", |p| p.list["armed"] == true).await;
    world.with(A, |d| d.acc = 100);
    page.until("an override on channel A", |p| p.state["overrides"]["A"]["phase"] == "active").await;
    assert_eq!(page.state["overrides"]["A"]["delta"], 12);
    assert_eq!(page.state["overrides"]["B"]["delta"], 12);
    world.with(A, |d| d.acc = 0);

    // Stop is the page's own and still works
    page.cmd("stopAll", json!({})).await;
    page.until("overrides cancelled", |p| p.state["overrides"]["A"].is_null() || p.state["overrides"]["A"]["phase"] != "active").await;
}
