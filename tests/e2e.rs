//! The whole server in one process: relay, engine, controller connection and web layer, with a simulated DG-LAB app
//! attached and a WebSocket client standing in for the browser. Everything runs over real sockets in real time.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use dg_lab_websocket_rs::{
    config::ConfigDir,
    controller,
    engine::{self, Engine, EngineHandle, Pairing},
    relay::{Relay, RelayConfig},
    sim::{self, SimState},
    store::{Library, load_workspace},
    web::{self, AppState},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::{Instant, sleep, timeout},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Server {
    addr: SocketAddr,
    dir: ConfigDir,
    engine: EngineHandle,
}

async fn start() -> Server {
    let dir = ConfigDir { path: std::env::temp_dir().join(format!("dgl-e2e-{}-{}", std::process::id(), rand::random::<u32>())) };
    dir.ensure().unwrap();
    let cfg = dir.load_config();
    let (library, _) = Library::load(&dir, &cfg.library);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let relay = Relay::new(RelayConfig::default());
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let pairing = Pairing { ws_base: format!("ws://127.0.0.1:{}/v4", addr.port()), iface: "test0".into(), ip: "127.0.0.1".into() };
    let (state, handle, rx) = Engine::new(cfg.clone(), cfg, dir.clone(), library, &load_workspace(&dir), pairing, out_tx, std::time::Instant::now());
    engine::spawn(state, rx);
    tokio::spawn(controller::run(format!("ws://127.0.0.1:{}/v4", addr.port()), handle.tx.clone(), out_rx));
    let app = web::router(AppState { relay, engine: handle.clone(), paw: None });
    tokio::spawn(async move { axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap() });
    Server { addr, dir, engine: handle }
}

/// A browser: reads the live feed and keeps the latest state.
struct Page {
    ws: Ws,
    state: Value,
}

impl Page {
    async fn open(addr: SocketAddr) -> Self {
        let (ws, _) = connect_async(format!("ws://{addr}/ui/ws")).await.unwrap();
        Page { ws, state: Value::Null }
    }

    async fn cmd(&mut self, cmd: &str, arg: Value) {
        self.ws.send(Message::text(json!({ "cmd": cmd, "arg": arg }).to_string())).await.unwrap();
    }

    /// Reads the feed until `pred` holds for the latest state.
    async fn until(&mut self, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if !self.state.is_null() && pred(&self.state) {
                return self.state.clone();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let msg = timeout(left, self.ws.next()).await.unwrap_or_else(|_| panic!("timed out waiting for: {what}\nlast state: {}", self.state));
            if let Some(Ok(Message::Text(t))) = msg {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                match v["t"].as_str() {
                    Some("state") => self.state = v["state"].clone(),
                    Some("tick") => {
                        // ticks carry the clocks; fold them into the state like the page does
                        for ch in ["A", "B"] {
                            for k in ["index", "cursor", "pos", "status"] {
                                self.state["playlists"][ch][k] = v["playlists"][ch][k].clone();
                            }
                            self.state["overrides"][ch] = v["overrides"][ch].clone();
                        }
                        self.state["session"]["status"] = v["session"]["status"].clone();
                        self.state["session"]["elapsed"] = v["session"]["elapsed"].clone();
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn http_get(addr: SocketAddr, path: &str) -> (u16, String, Vec<u8>) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&buf[..split]).to_string();
    let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, head.to_lowercase(), buf[split + 4..].to_vec())
}

/// A page, an attached simulated app, and a box that is ready.
async fn ready() -> (Server, Page, Arc<std::sync::Mutex<SimState>>) {
    let (server, page, app, _task) = ready_with_task().await;
    (server, page, app)
}

/// As [`ready`], and the task running the simulated app, so a test can disconnect it.
async fn ready_with_task() -> (Server, Page, Arc<std::sync::Mutex<SimState>>, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let server = start().await;
    let mut page = Page::open(server.addr).await;
    let st = page.until("the controller to connect to the relay", |s| s["pairing"]["controllerId"].as_str().is_some_and(|i| !i.is_empty())).await;
    let tid = st["pairing"]["controllerId"].as_str().unwrap().to_string();
    assert_eq!(st["link"], "waiting");

    // the pairing address is what the app is told to connect to
    let (app, task) = sim::spawn(format!("ws://{}/v4?tid={tid}", server.addr));
    let st = page.until("the box to be ready", |s| s["link"] == "ready").await;
    assert_eq!(st["device"]["name"], "Coyote 3.0");
    (server, page, app, task)
}

fn frames_valid(app: &Arc<std::sync::Mutex<SimState>>) {
    let s = app.lock().unwrap();
    assert_eq!(s.bad_frames, 0, "the box rejected a frame");
    for ch in 0..2 {
        assert!(s.played[ch].iter().all(|f| sim::frame_is_valid(f)));
    }
}

#[tokio::test]
async fn the_page_and_its_assets_are_served() {
    let server = start().await;
    let (code, head, body) = http_get(server.addr, "/").await;
    assert_eq!(code, 200);
    assert!(head.contains("text/html"));
    assert!(String::from_utf8_lossy(&body).contains("Coyote console"));
    for (path, mime) in [("/js/app.js", "javascript"), ("/css/app.css", "text/css"), ("/vendor/jquery/jquery.min.js", "javascript"), ("/vendor/bootstrap/bootstrap.min.css", "text/css"), ("/data/waveforms.json", "json"), ("/vendor/fonts/bricolage-grotesque-latin-standard-normal.woff2", "font")] {
        let (c, h, b) = http_get(server.addr, path).await;
        assert_eq!(c, 200, "{path}");
        assert!(h.contains(mime), "{path}: {h}");
        assert!(!b.is_empty());
    }
    assert_eq!(http_get(server.addr, "/nope").await.0, 404);
    assert_eq!(http_get(server.addr, "/README.md").await.0, 404, "docs are not served");
}

#[tokio::test]
async fn the_qr_code_is_for_the_current_pairing_address() {
    let server = start().await;
    let mut page = Page::open(server.addr).await;
    let st = page.until("the controller id", |s| s["pairing"]["controllerId"].as_str().is_some_and(|i| !i.is_empty())).await;
    let tid = st["pairing"]["controllerId"].as_str().unwrap();
    assert_eq!(st["pairing"]["url"], format!("ws://127.0.0.1:{}/v4?tid={tid}", server.addr.port()));
    let (code, head, body) = http_get(server.addr, &format!("/api/qr.svg?tid={tid}")).await;
    assert_eq!(code, 200);
    assert!(head.contains("image/svg+xml") && head.contains("no-store"));
    assert!(String::from_utf8_lossy(&body).contains("<svg"));
}

#[tokio::test]
async fn a_page_that_connects_late_gets_the_current_state_at_once() {
    let server = start().await;
    sleep(Duration::from_millis(600)).await;
    let mut late = Page::open(server.addr).await;
    let st = late.until("a state", |s| s["pairing"]["controllerId"].as_str().is_some_and(|i| !i.is_empty())).await;
    assert_eq!(st["limits"]["ceiling"], 200);
    drop(server.engine);
}

#[tokio::test]
async fn playing_a_playlist_reaches_the_box_as_valid_frames_kept_two_seconds_ahead() {
    let (_server, mut page, app) = ready().await;
    page.cmd("add", json!({ "ch": "A", "wf": "TIDE", "dur": 30, "level": 0 })).await;
    page.cmd("play", json!({ "ch": "A" })).await;
    page.until("channel A playing", |s| s["playlists"]["A"]["status"] == "playing").await;
    sleep(Duration::from_millis(3000)).await;
    {
        let s = app.lock().unwrap();
        // about 30 frames played in 3 s, and about 20 more waiting
        assert!((25..=35).contains(&s.played[0].len()), "played {}", s.played[0].len());
        assert!((10..=30).contains(&s.queued[0]), "queued {}", s.queued[0]);
        assert!(s.played[1].is_empty());
        // the frames are the waveform, in order
        let w = dg_lab_websocket_rs::wave::get("TIDE").unwrap();
        for (i, f) in s.played[0].iter().enumerate() {
            assert_eq!(f, w.frame_at(i as u64 * 100), "frame {i}");
        }
    }
    frames_valid(&app);
}

#[tokio::test]
async fn levels_follow_the_base_and_items_and_the_page_sees_what_the_box_reports() {
    let (_server, mut page, app) = ready().await;
    page.cmd("add", json!({ "ch": "A", "wf": "TIDE", "dur": 30, "level": 6 })).await;
    page.cmd("intensity", json!({ "ch": "A", "target": 40 })).await;
    sleep(Duration::from_millis(600)).await;
    assert_eq!(app.lock().unwrap().level[0], 40, "base level only: nothing is playing");
    page.cmd("play", json!({ "ch": "A" })).await;
    sleep(Duration::from_millis(800)).await;
    assert_eq!(app.lock().unwrap().level[0], 46, "base plus the item's +6");
    let st = page.until("the page to show 46", |s| s["channels"]["A"]["level"] == 46).await;
    assert_eq!(st["channels"]["A"]["base"], 40);
}

#[tokio::test]
async fn an_override_adds_temporarily_and_the_playlist_carries_on() {
    let (_server, mut page, app) = ready().await;
    page.cmd("add", json!({ "ch": "A", "wf": "TIDE", "dur": 60, "level": 0 })).await;
    page.cmd("intensity", json!({ "ch": "A", "target": 30 })).await;
    page.cmd("play", json!({ "ch": "A" })).await;
    sleep(Duration::from_millis(1500)).await;
    let before = app.lock().unwrap().played[0].len();

    page.cmd("override", json!({ "ch": "A", "delta": 15, "dur": 2, "wf": "SHADE" })).await;
    page.until("the override to be active", |s| s["overrides"]["A"]["phase"] == "active").await;
    sleep(Duration::from_millis(400)).await;
    {
        let s = app.lock().unwrap();
        assert_eq!(s.temp[0], 15);
        assert_eq!(s.output(0), 45, "30 plus the temporary 15");
        assert_eq!(s.level[0], 30, "the level itself is untouched");
    }
    page.until("the override to end", |s| s["overrides"]["A"].is_null()).await;
    sleep(Duration::from_millis(1200)).await;
    {
        let s = app.lock().unwrap();
        assert_eq!(s.temp[0], 0, "reverted by the app");
        assert_eq!(s.output(0), 30);
        assert!(s.played[0].len() > before + 20, "the override's frames played, then the playlist resumed");
    }
    frames_valid(&app);
}

#[tokio::test]
async fn the_page_sees_each_channels_circuit_status_as_the_box_reports_it() {
    let (_srv, mut page, app) = ready().await;
    // nothing is playing: the box reports "no output" on both channels
    page.until("both circuits report no output", |s| s["channels"]["A"]["circuit"] == 0 && s["channels"]["B"]["circuit"] == 0).await;
    // an electrode comes off channel B while a level is set
    {
        let mut a = app.lock().unwrap();
        a.circuit_override[1] = Some(1);
    }
    page.until("channel B reports an open circuit", |s| s["channels"]["B"]["circuit"] == 1 && s["channels"]["A"]["circuit"] == 0).await;
    {
        let mut a = app.lock().unwrap();
        a.circuit_override[1] = None;
        a.level[0] = 20;
    }
    page.until("A normal, B back to no output", |s| s["channels"]["A"]["circuit"] == 2 && s["channels"]["B"]["circuit"] == 0).await;
}

#[tokio::test]
async fn a_button_tapped_in_the_app_runs_what_it_is_set_to_and_the_page_is_told() {
    let (srv, mut page, app) = ready().await;
    page.cmd("setButton", json!({ "n": 2, "action": { "do": "level", "ch": "A", "delta": 4 } })).await;
    page.cmd("setButton", json!({ "n": 5, "action": { "do": "stop" } })).await;
    page.until("the buttons are set", |s| s["buttons"][2]["do"] == "level" && s["buttons"][5]["do"] == "stop").await;
    app.lock().unwrap().taps.push(2);
    let st = page.until("the tap raised channel A and was announced", |s| s["channels"]["A"]["base"] == 4 && s["phone"]["press"]["button"] == 2).await;
    assert_eq!(st["phone"]["press"]["ok"], true);
    assert!(st["phone"]["press"]["text"].as_str().unwrap().contains("channel A +4"));
    app.lock().unwrap().taps.push(5);
    page.until("the stop button took the level back to 0", |s| s["channels"]["A"]["base"] == 0 && s["phone"]["press"]["button"] == 5).await;
    // the choice is in config.json, so it survives a restart
    let saved = srv.dir.load_config();
    assert_eq!(saved.buttons.len(), 10);
    assert!(saved.buttons[2].is_some() && saved.buttons[5].is_some());
}

#[tokio::test]
async fn the_page_sees_how_quickly_the_app_answers() {
    let (_srv, mut page, _app) = ready().await;
    let st = page.until("a ping has been answered", |s| s["app"]["ping"]["ms"].is_u64()).await;
    assert!(st["app"]["ping"]["ms"].as_u64().unwrap() < 1000);
    assert_eq!(st["app"]["ping"]["silent"], json!(null));
}

#[tokio::test]
async fn a_channel_the_app_limits_is_held_to_that_limit_and_the_page_is_told() {
    let server = start().await;
    let mut page = Page::open(server.addr).await;
    let st = page.until("the controller to connect to the relay", |s| s["pairing"]["controllerId"].as_str().is_some_and(|i| !i.is_empty())).await;
    let tid = st["pairing"]["controllerId"].as_str().unwrap().to_string();
    let mut initial = SimState::new();
    initial.caps = [Some(100), None];
    initial.battery = 0;
    let (app, _task) = sim::spawn_with(format!("ws://{}/v4?tid={tid}", server.addr), initial);
    let st = page.until("the box to be ready", |s| s["link"] == "ready").await;

    assert_eq!((st["channels"]["A"]["cap"].as_u64(), st["channels"]["B"]["cap"].as_u64()), (Some(100), Some(200)));
    assert_eq!(st["channels"]["A"]["limit"]["cap"], 100);
    assert_eq!(st["device"]["battery"], json!(null), "a battery of 0 is not shown as a reading");

    page.cmd("intensity", json!({ "ch": "A", "target": 150 })).await;
    let st = page.until("A at its limit", |s| s["channels"]["A"]["base"] == 100).await;
    assert_eq!(st["channels"]["A"]["base"], 100);
    // the box really is at the limit, not left chasing 150
    page.until("the box reports 100", |s| s["channels"]["A"]["level"] == 100 && s["channels"]["A"]["target"] == 100).await;
    sleep(Duration::from_millis(600)).await;
    assert_eq!(app.lock().unwrap().output(0), 100);
}

#[tokio::test]
async fn stop_sets_everything_to_zero_and_empties_the_boxs_queues() {
    let (_server, mut page, app) = ready().await;
    page.cmd("add", json!({ "ch": "A", "wf": "TIDE", "dur": 60, "level": 0 })).await;
    page.cmd("add", json!({ "ch": "B", "wf": "CLIMB", "dur": 60, "level": 0 })).await;
    page.cmd("intensity", json!({ "ch": "A", "target": 50 })).await;
    page.cmd("intensity", json!({ "ch": "B", "target": 35 })).await;
    page.cmd("sessionStart", json!({})).await;
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(app.lock().unwrap().level, [50, 35]);

    page.cmd("stopAll", json!({})).await;
    let st = page.until("everything stopped", |s| s["session"]["status"] == "stopped" && s["channels"]["A"]["base"] == 0).await;
    sleep(Duration::from_millis(400)).await;
    let s = app.lock().unwrap();
    assert_eq!(s.level, [0, 0]);
    assert_eq!(s.queued, [0, 0]);
    assert!(s.clears[0] >= 1 && s.clears[1] >= 1);
    assert_eq!(st["playlists"]["A"]["status"], "stopped");
    let played = (s.played[0].len(), s.played[1].len());
    drop(s);
    sleep(Duration::from_millis(1000)).await;
    let s = app.lock().unwrap();
    assert_eq!((s.played[0].len(), s.played[1].len()), played, "nothing plays after stop");
}

#[tokio::test]
async fn the_max_intensity_is_enforced_end_to_end_and_saved() {
    let (server, mut page, app) = ready().await;
    page.cmd("setCeiling", json!({ "value": 60 })).await;
    page.cmd("intensity", json!({ "ch": "A", "target": 150 })).await;
    sleep(Duration::from_millis(800)).await;
    assert_eq!(app.lock().unwrap().level[0], 60, "never above the max, whatever the page asks");
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(server.dir.file("config.json")).unwrap()).unwrap();
    assert_eq!(cfg["maxIntensity"], 60);
}

#[tokio::test]
async fn a_level_the_box_will_not_reach_does_not_make_the_server_push_forever() {
    let (_server, mut page, app) = ready().await;
    app.lock().unwrap().soft = [30, 200];
    page.cmd("intensity", json!({ "ch": "A", "target": 120 })).await;
    sleep(Duration::from_millis(4000)).await;
    let n = app.lock().unwrap().count_ops(3, 0);
    assert!((1..=3).contains(&n), "{n} steps");
    assert_eq!(app.lock().unwrap().level[0], 30);
    sleep(Duration::from_millis(2000)).await;
    assert_eq!(app.lock().unwrap().count_ops(3, 0), n);
}

#[tokio::test]
async fn saved_playlists_and_sessions_are_files_and_the_page_can_load_them() {
    let (server, mut page, _app) = ready().await;
    page.cmd("add", json!({ "ch": "A", "wf": "TIDE", "dur": 45, "level": 4 })).await;
    page.cmd("save", json!({ "ch": "A", "name": "Warm-up" })).await;
    page.cmd("saveSession", json!({ "name": "Evening routine" })).await;
    let st = page.until("both saved", |s| s["saved"]["playlists"].as_array().is_some_and(|a| !a.is_empty()) && s["saved"]["sessions"].as_array().is_some_and(|a| !a.is_empty())).await;
    assert_eq!(st["config"]["library"]["playlists"][0], json!({ "name": "Warm-up", "slug": "warm-up" }));
    assert!(server.dir.file("playlists/warm-up.json").exists());
    assert!(server.dir.file("sessions/evening-routine.json").exists());

    page.cmd("clear", json!({})).await;
    page.cmd("load", json!({ "ch": "B", "name": "Warm-up" })).await;
    let st = page.until("loaded on B", |s| s["playlists"]["B"]["items"].as_array().is_some_and(|a| a.len() == 1)).await;
    assert_eq!(st["playlists"]["B"]["items"][0]["level"], 4);
    assert_eq!(st["playlists"]["B"]["status"], "stopped", "loading never starts output");
}

#[tokio::test]
async fn losing_the_app_stops_everything_and_returns_to_waiting() {
    let (_server, mut page, app, task) = ready_with_task().await;
    page.cmd("add", json!({ "ch": "A", "wf": "TIDE", "dur": 60, "level": 0 })).await;
    page.cmd("sessionStart", json!({})).await;
    page.until("running", |s| s["session"]["status"] == "running").await;
    sleep(Duration::from_millis(600)).await;

    task.abort(); // the phone goes away: its socket closes
    let st = page.until("the server to notice", |s| s["link"] == "waiting").await;
    assert_eq!(st["session"]["status"], "stopped");
    assert_eq!(st["playlists"]["A"]["status"], "stopped");
    let n = app.lock().unwrap().log.len();
    sleep(Duration::from_millis(1000)).await;
    assert_eq!(app.lock().unwrap().log.len(), n, "nothing more is sent to a box that is gone");
}

#[tokio::test]
async fn a_second_app_can_take_over_after_the_first_leaves() {
    let (server, mut page, _app, task) = ready_with_task().await;
    let tid = page.state["pairing"]["controllerId"].as_str().unwrap().to_string();
    task.abort();
    page.until("waiting", |s| s["link"] == "waiting").await;
    let (_app2, _t2) = sim::spawn(format!("ws://{}/v4?tid={tid}", server.addr));
    page.until("ready again", |s| s["link"] == "ready").await;
}

#[tokio::test]
async fn the_relay_accepts_an_app_on_any_path() {
    // The V4 protocol allows any path, and the DG-LAB kit's own example has a trailing slash (`/v4/?tid=`).
    let server = start().await;
    let mut page = Page::open(server.addr).await;
    let st = page.until("the controller id", |s| s["pairing"]["controllerId"].as_str().is_some_and(|i| !i.is_empty())).await;
    let tid = st["pairing"]["controllerId"].as_str().unwrap().to_string();
    for path in ["/v4", "/v4/", "/", "/relay/v4", "/some/where/else/"] {
        let (mut app, _) = connect_async(format!("ws://{}{path}?tid={tid}", server.addr)).await.unwrap_or_else(|e| panic!("{path}: {e}"));
        let hello: Value = serde_json::from_str(app.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(hello["type"], "hello", "{path}");
        let attached: Value = serde_json::from_str(app.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(attached, json!({ "type": "controller_attached", "clientId": tid }), "{path}");
    }
    // a plain page request is still the page, and a path with nothing on it is still a 404
    assert_eq!(http_get(server.addr, "/v4/").await.0, 404);
    assert_eq!(http_get(server.addr, "/").await.0, 200);
}

#[tokio::test]
async fn the_page_socket_gets_keepalive_pings_so_an_idle_connection_is_not_cut() {
    // (the interval is 15 s, so this only checks that the socket stays up and usable after quiet time)
    let server = start().await;
    let mut page = Page::open(server.addr).await;
    page.until("a state", |s| s["pairing"]["controllerId"].as_str().is_some_and(|i| !i.is_empty())).await;
    sleep(Duration::from_millis(1500)).await;
    page.cmd("sessionLength", json!({ "length": 900 })).await;
    page.until("the change", |s| s["session"]["length"] == 900).await;
}

#[tokio::test]
async fn two_phones_with_a_3_0_and_a_2_0_are_driven_at_once_with_each_ones_own_frames() {
    let server = start().await;
    let mut page = Page::open(server.addr).await;
    let st = page.until("the controller to connect to the relay", |s| s["pairing"]["controllerId"].as_str().is_some_and(|i| !i.is_empty())).await;
    let tid = st["pairing"]["controllerId"].as_str().unwrap().to_string();
    let url = format!("ws://{}/v4?tid={tid}", server.addr);
    let (box1, _t1) = sim::spawn_with(url.clone(), SimState::with_box("IDzSTKAL", "COYOTE_030"));
    page.until("the first box", |s| s["link"] == "ready").await;
    let (box2, _t2) = sim::spawn_with(url, SimState::with_box("K3vQm9Tw", "COYOTE_020"));
    let st = page.until("both boxes", |s| s["boxes"].as_array().is_some_and(|b| b.len() == 2 && b[1]["connected"] == true)).await;
    assert_eq!((st["boxes"][0]["label"].as_str(), st["boxes"][1]["label"].as_str()), (Some("Coyote 3.0"), Some("Coyote 2.0")));
    assert_eq!(st["boxes"][1]["channels"]["A"]["circuit"], json!(null), "a 2.0 reports no circuit status");

    page.cmd("add", json!({ "box": "box-1", "ch": "A", "wf": "TIDE", "dur": 30 })).await;
    page.cmd("add", json!({ "box": "box-2", "ch": "A", "wf": "TIDE", "dur": 30 })).await;
    page.cmd("play", json!({ "box": "all", "ch": "A" })).await;
    sleep(Duration::from_millis(2500)).await;
    for (name, app) in [("3.0", &box1), ("2.0", &box2)] {
        let s = app.lock().unwrap();
        assert_eq!(s.bad_frames, 0, "the {name} rejected a frame");
        assert!(s.played[0].len() >= 10, "the {name} played {} frames", s.played[0].len());
        assert!(s.played[1].is_empty(), "channel B of the {name} was not asked to play");
    }
    assert!(box2.lock().unwrap().played[0].iter().all(|f| sim::frame_is_valid_v2(f)));
    assert!(box1.lock().unwrap().played[0].iter().all(|f| sim::frame_is_valid(f)));

    page.cmd("stopAll", json!({})).await;
    let st = page.until("everything stopped", |s| s["boxes"].as_array().is_some_and(|b| b.iter().all(|x| x["playlists"]["A"]["status"] == "stopped"))).await;
    assert_eq!(st["session"]["status"], "stopped");
    sleep(Duration::from_millis(600)).await;
    for app in [&box1, &box2] {
        assert!(app.lock().unwrap().clears[0] >= 1, "Stop cleared the queue on every box");
    }
}
