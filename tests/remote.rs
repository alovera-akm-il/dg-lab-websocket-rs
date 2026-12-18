//! Remote access over real sockets: the switch is flipped from a page, `remote.rs` finds the address (here from a stand-in for
//! `tailscale serve`), and the pairing code the page shows follows it.

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use dg_lab_websocket_rs::{
    config::ConfigDir,
    controller,
    engine::{self, Engine, Pairing},
    relay::{Relay, RelayConfig},
    remote::{self, Resolver},
    store::{Library, load_workspace},
    web::{self, AppState},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
    time::{Instant, timeout},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

const SERVE_ENTRY: &str = r#"{
  "TCP": { "4000": { "HTTPS": true } },
  "Web": { "veda-terminal.ermine-fiordland.ts.net:4000": { "Handlers": { "/": { "Proxy": "http://127.0.0.1:4000" } } } }
}"#;

/// A resolver that answers from `tailscale serve status` text, as the real one would, and counts how often it is asked.
fn resolver_over(answers: Vec<Result<&'static str, &'static str>>, asked: Arc<AtomicUsize>) -> Resolver {
    slow_resolver_over(answers, asked, 0)
}

/// The same, taking `ms` to answer, as running `tailscale` does.
fn slow_resolver_over(answers: Vec<Result<&'static str, &'static str>>, asked: Arc<AtomicUsize>, ms: u64) -> Resolver {
    Arc::new(move || {
        let n = asked.fetch_add(1, Ordering::SeqCst);
        // the last answer is repeated once the list runs out
        let answer = answers[n.min(answers.len() - 1)];
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            match answer {
                Ok(json) => remote::route_from_serve(json, 4000),
                Err(why) => Err(why.to_string()),
            }
        })
    })
}

/// The whole server on loopback, with remote access offered and `resolve` saying where the console is served.
async fn start(resolve: Resolver, retry_ms: u64) -> SocketAddr {
    let dir = ConfigDir { path: std::env::temp_dir().join(format!("dgl-remote-{}-{}", std::process::id(), rand::random::<u32>())) };
    dir.ensure().unwrap();
    let cfg = dir.load_config();
    let (library, _) = Library::load(&dir, &cfg.library);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let relay = Relay::new(RelayConfig::default());
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let pairing = Pairing { ws_base: format!("ws://127.0.0.1:{}/v4", addr.port()), iface: "test0".into(), ip: "127.0.0.1".into() };
    let (mut state, handle, rx) = Engine::new(cfg.clone(), cfg, dir.clone(), library, &load_workspace(&dir), pairing, out_tx, std::time::Instant::now());
    let (want, follow) = watch::channel(false);
    state.set_remote_link(want);
    engine::spawn(state, rx);
    tokio::spawn(controller::run(format!("ws://127.0.0.1:{}/v4", addr.port()), handle.tx.clone(), out_rx));
    remote::spawn(follow, handle.tx.clone(), resolve, remote::Timing { retry: Duration::from_millis(retry_ms), recheck: Duration::from_millis(retry_ms) });
    let app = web::router(AppState { relay, engine: handle, paw: None });
    tokio::spawn(async move { axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap() });
    addr
}

/// A browser: reads the feed and keeps the latest state.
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

    /// Reads whatever the server sends for `ms` and keeps the latest state, so that what is checked afterwards is not left over from
    /// before.
    async fn settle(&mut self, ms: u64) {
        let end = Instant::now() + Duration::from_millis(ms);
        while let Ok(Some(msg)) = timeout(end.saturating_duration_since(Instant::now()), self.ws.next()).await {
            if let Ok(Message::Text(t)) = msg {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                if v["t"] == "state" {
                    self.state = v["state"].clone();
                }
            }
        }
    }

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
                if v["t"] == "state" {
                    self.state = v["state"].clone();
                }
            }
        }
    }
}

fn has_id(s: &Value) -> bool {
    s["pairing"]["controllerId"].as_str().is_some_and(|c| !c.is_empty())
}

#[tokio::test]
async fn the_pairing_code_moves_to_the_tailscale_address_when_switched_on_and_back_when_off() {
    let asked = Arc::new(AtomicUsize::new(0));
    let addr = start(resolver_over(vec![Ok(SERVE_ENTRY)], asked.clone()), 10_000).await;
    let mut page = Page::open(addr).await;
    let st = page.until("a controller id", has_id).await;
    let tid = st["pairing"]["controllerId"].as_str().unwrap().to_string();
    assert_eq!((st["remote"]["supported"].as_bool(), st["remote"]["on"].as_bool(), st["pairing"]["via"].as_str()), (Some(true), Some(false), Some("wifi")));
    assert_eq!(asked.load(Ordering::SeqCst), 0, "Tailscale is not asked about while the switch is off");

    page.cmd("setRemote", json!({ "on": true })).await;
    let st = page.until("the tailscale address", |s| s["remote"]["active"] == true).await;
    assert_eq!(st["pairing"]["url"], format!("wss://veda-terminal.ermine-fiordland.ts.net:4000/v4?tid={tid}"));
    assert_eq!(st["pairing"]["via"], "tailscale");
    assert_eq!(st["remote"]["page"], "https://veda-terminal.ermine-fiordland.ts.net:4000/");

    page.cmd("setRemote", json!({ "on": false })).await;
    let st = page.until("the Wi-Fi address back", |s| s["pairing"]["via"] == "wifi").await;
    assert_eq!(st["pairing"]["url"], format!("ws://127.0.0.1:{}/v4?tid={tid}", addr.port()));
    assert_eq!((st["remote"]["on"].as_bool(), st["remote"]["active"].as_bool()), (Some(false), Some(false)));
}

#[tokio::test]
async fn switching_off_and_straight_back_on_still_ends_on_the_tailscale_address() {
    // the switch can go off and on again before the lookup has seen it off, and the lookup finds just what it found before
    let asked = Arc::new(AtomicUsize::new(0));
    let addr = start(slow_resolver_over(vec![Ok(SERVE_ENTRY)], asked.clone(), 150), 10_000).await;
    let mut page = Page::open(addr).await;
    page.until("a controller id", has_id).await;
    page.cmd("setRemote", json!({ "on": true })).await;
    page.until("the tailscale address", |s| s["remote"]["active"] == true).await;

    for _ in 0..5 {
        page.cmd("setRemote", json!({ "on": false })).await;
        page.cmd("setRemote", json!({ "on": true })).await;
    }
    // let everything the commands set going finish (a lookup takes 150 ms here), then look at what the page was last told
    page.settle(1500).await;
    let st = page.state.clone();
    assert_eq!(st["remote"]["on"], true, "{st}");
    assert_eq!((st["remote"]["active"].as_bool(), st["pairing"]["via"].as_str()), (Some(true), Some("tailscale")), "the address was lost: {}", st["remote"]);
}

#[tokio::test]
async fn an_address_that_is_not_there_yet_is_looked_for_again_and_announced_once() {
    // Tailscale is not up for the first two looks, then it is
    let asked = Arc::new(AtomicUsize::new(0));
    let addr = start(resolver_over(vec![Err("Tailscale said: not running"), Err("Tailscale said: not running"), Ok(SERVE_ENTRY)], asked.clone()), 30).await;
    let mut page = Page::open(addr).await;
    page.until("a controller id", has_id).await;
    page.cmd("setRemote", json!({ "on": true })).await;

    let st = page.until("the reason", |s| s["remote"]["note"].is_string()).await;
    assert_eq!(st["remote"]["note"], "Tailscale said: not running");
    assert_eq!(st["pairing"]["via"], "wifi", "the code stays on Wi-Fi meanwhile");
    let seq = st["notice"]["seq"].clone();

    let st = page.until("the address once it is found", |s| s["remote"]["active"] == true).await;
    assert_eq!(st["pairing"]["via"], "tailscale");
    assert!(st["remote"]["note"].is_null());
    assert_eq!(seq, json!(1), "the failure was announced to the page once, not once for each look");
    assert!(asked.load(Ordering::SeqCst) >= 3);
}
