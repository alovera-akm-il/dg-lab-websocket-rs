//! The V4 relay, exercised over real WebSocket connections. These mirror the behaviour of
//! `dglab-websocket-server/v4-server.ts` (docs/RESEARCH.md, section 2.1).

use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Router,
    extract::{Query, State, WebSocketUpgrade},
    response::Response,
    routing::get,
};
use dg_lab_websocket_rs::relay::{Relay, RelayConfig};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn handler(
    State(relay): State<Arc<Relay>>,
    Query(q): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    let tid = q.get("tid").or_else(|| q.get("targetId")).cloned();
    ws.on_upgrade(move |socket| relay.serve_socket(socket, tid))
}

async fn start(cfg: RelayConfig) -> SocketAddr {
    let relay = Relay::new(cfg);
    let app = Router::new().route("/v4", get(handler)).with_state(relay);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn connect(addr: SocketAddr, query: &str) -> Ws {
    connect_async(format!("ws://{addr}/v4{query}")).await.unwrap().0
}

async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::text(v.to_string())).await.unwrap();
}

/// The next JSON text frame, skipping pings and pongs.
async fn recv(ws: &mut Ws) -> Value {
    loop {
        match timeout(Duration::from_secs(3), ws.next()).await.expect("timed out waiting for a frame") {
            Some(Ok(Message::Text(t))) => return serde_json::from_str(t.as_str()).unwrap(),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            other => panic!("expected a text frame, got {other:?}"),
        }
    }
}

/// The close code the peer closed with.
async fn recv_close(ws: &mut Ws) -> u16 {
    loop {
        match timeout(Duration::from_secs(3), ws.next()).await.expect("timed out waiting for close") {
            Some(Ok(Message::Close(Some(f)))) => return u16::from(f.code),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            other => panic!("expected a close frame, got {other:?}"),
        }
    }
}

/// A controller and one attached app client. Returns (controller, controller id, app, app id).
async fn paired(addr: SocketAddr) -> (Ws, String, Ws, String) {
    let mut ctrl = connect(addr, "").await;
    let hello = recv(&mut ctrl).await;
    assert_eq!(hello["type"], "hello");
    let cid = hello["clientId"].as_str().unwrap().to_string();

    let mut app = connect(addr, &format!("?tid={cid}")).await;
    let app_hello = recv(&mut app).await;
    let aid = app_hello["clientId"].as_str().unwrap().to_string();
    assert_eq!(recv(&mut app).await, json!({ "type": "controller_attached", "clientId": cid }));
    assert_eq!(recv(&mut ctrl).await, json!({ "type": "client_attached", "clientId": aid }));
    (ctrl, cid, app, aid)
}

#[tokio::test]
async fn controller_gets_an_eight_character_hex_id() {
    let addr = start(RelayConfig::default()).await;
    let mut ctrl = connect(addr, "").await;
    let hello = recv(&mut ctrl).await;
    let id = hello["clientId"].as_str().unwrap();
    assert_eq!(id.len(), 8);
    assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
}

#[tokio::test]
async fn messages_are_routed_both_ways_and_data_is_untouched() {
    let addr = start(RelayConfig::default()).await;
    let (mut ctrl, _cid, mut app, aid) = paired(addr).await;

    let data = json!({ "t": "req", "reqId": "7", "m": "device.op", "data": { "s": "slot-0", "v": ["0A0A0A0A00000000"], "n": [1, 2.5, null] } });
    send(&mut ctrl, json!({ "type": "message", "clientId": aid, "data": data })).await;
    // the app receives the data without the target id
    assert_eq!(recv(&mut app).await, json!({ "type": "message", "data": data }));

    let reply = json!({ "t": "resp", "reqId": "7", "result": { "reason": "completed" } });
    send(&mut app, json!({ "type": "message", "data": reply })).await;
    // the controller learns which app it came from
    assert_eq!(recv(&mut ctrl).await, json!({ "type": "message", "clientId": aid, "data": reply }));
}

#[tokio::test]
async fn controller_errors_for_a_missing_or_unknown_target() {
    let addr = start(RelayConfig::default()).await;
    let (mut ctrl, _cid, _app, _aid) = paired(addr).await;

    send(&mut ctrl, json!({ "type": "message", "data": {} })).await;
    let e = recv(&mut ctrl).await;
    assert_eq!((e["type"].as_str(), e["code"].as_str()), (Some("error"), Some("bad_request")));
    assert_eq!(e["message"], "message.clientId is required");

    send(&mut ctrl, json!({ "type": "message", "clientId": "deadbeef", "data": {} })).await;
    assert_eq!(recv(&mut ctrl).await, json!({ "type": "error", "code": "client_not_found", "clientId": "deadbeef" }));
}

#[tokio::test]
async fn an_app_with_an_unknown_controller_is_rejected_with_4001() {
    let addr = start(RelayConfig::default()).await;
    let mut app = connect(addr, "?tid=00000000").await;
    assert_eq!(recv(&mut app).await["type"], "hello");
    assert_eq!(recv(&mut app).await, json!({ "type": "error", "code": "controller_not_found" }));
    assert_eq!(recv_close(&mut app).await, 4001);
}

#[tokio::test]
async fn target_id_is_accepted_as_an_alias_for_tid() {
    let addr = start(RelayConfig::default()).await;
    let mut ctrl = connect(addr, "").await;
    let cid = recv(&mut ctrl).await["clientId"].as_str().unwrap().to_string();
    let mut app = connect(addr, &format!("?targetId={cid}")).await;
    recv(&mut app).await;
    assert_eq!(recv(&mut app).await["type"], "controller_attached");
}

#[tokio::test]
async fn controller_disconnect_kicks_its_apps_with_4000() {
    let addr = start(RelayConfig::default()).await;
    let (ctrl, cid, mut app, _aid) = paired(addr).await;
    drop(ctrl);
    assert_eq!(recv(&mut app).await, json!({ "type": "controller_disconnected", "clientId": cid }));
    assert_eq!(recv_close(&mut app).await, 4000);
}

#[tokio::test]
async fn app_disconnect_is_reported_to_the_controller() {
    let addr = start(RelayConfig::default()).await;
    let (mut ctrl, _cid, app, aid) = paired(addr).await;
    drop(app);
    assert_eq!(recv(&mut ctrl).await, json!({ "type": "client_disconnected", "clientId": aid }));
}

#[tokio::test]
async fn several_apps_can_attach_and_are_addressed_individually() {
    let addr = start(RelayConfig::default()).await;
    let (mut ctrl, cid, mut app1, aid1) = paired(addr).await;

    let mut app2 = connect(addr, &format!("?tid={cid}")).await;
    let aid2 = recv(&mut app2).await["clientId"].as_str().unwrap().to_string();
    recv(&mut app2).await; // controller_attached
    assert_eq!(recv(&mut ctrl).await["clientId"], aid2);

    send(&mut ctrl, json!({ "type": "message", "clientId": aid2, "data": { "n": 2 } })).await;
    assert_eq!(recv(&mut app2).await["data"]["n"], 2);
    // app 1 saw nothing: the next thing it gets is a reply to its own message
    send(&mut app1, json!({ "type": "message", "data": { "from": 1 } })).await;
    assert_eq!(recv(&mut ctrl).await, json!({ "type": "message", "clientId": aid1, "data": { "from": 1 } }));
}

#[tokio::test]
async fn ping_is_answered_with_a_timestamped_pong() {
    let addr = start(RelayConfig::default()).await;
    let mut ctrl = connect(addr, "").await;
    recv(&mut ctrl).await;
    send(&mut ctrl, json!({ "type": "ping" })).await;
    let pong = recv(&mut ctrl).await;
    assert_eq!(pong["type"], "pong");
    assert!(pong["ts"].as_u64().unwrap() > 1_600_000_000_000);
}

#[tokio::test]
async fn a_controller_with_no_app_is_closed_after_the_idle_timeout_with_4002() {
    let cfg = RelayConfig { idle_timeout: Some(Duration::from_millis(300)), ..RelayConfig::default() };
    let addr = start(cfg).await;
    let mut ctrl = connect(addr, "").await;
    recv(&mut ctrl).await;
    assert_eq!(recv(&mut ctrl).await, json!({ "type": "idle_timeout" }));
    assert_eq!(recv_close(&mut ctrl).await, 4002);
}

#[tokio::test]
async fn attaching_an_app_cancels_the_idle_timeout() {
    let cfg = RelayConfig { idle_timeout: Some(Duration::from_millis(400)), ..RelayConfig::default() };
    let addr = start(cfg).await;
    let (mut ctrl, _cid, _app, _aid) = paired(addr).await;
    // well past the timeout: the controller is still connected and can still ping
    tokio::time::sleep(Duration::from_millis(900)).await;
    send(&mut ctrl, json!({ "type": "ping" })).await;
    assert_eq!(recv(&mut ctrl).await["type"], "pong");
}

#[tokio::test]
async fn the_idle_timer_restarts_when_the_last_app_leaves() {
    let cfg = RelayConfig { idle_timeout: Some(Duration::from_millis(400)), ..RelayConfig::default() };
    let addr = start(cfg).await;
    let (mut ctrl, _cid, app, _aid) = paired(addr).await;
    drop(app);
    assert_eq!(recv(&mut ctrl).await["type"], "client_disconnected");
    assert_eq!(recv(&mut ctrl).await, json!({ "type": "idle_timeout" }));
    assert_eq!(recv_close(&mut ctrl).await, 4002);
}

#[tokio::test]
async fn heartbeats_are_broadcast() {
    let cfg = RelayConfig { heartbeat: Duration::from_millis(150), ..RelayConfig::default() };
    let relay = Relay::new(cfg);
    let _hb = relay.spawn_heartbeat();
    let app = Router::new().route("/v4", get(handler)).with_state(relay);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut ctrl = connect(addr, "").await;
    recv(&mut ctrl).await;
    assert_eq!(recv(&mut ctrl).await, json!({ "type": "heartbeat" }));
}
