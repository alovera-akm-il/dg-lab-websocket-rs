//! The V4 relay: a port of `dglab-websocket-server/v4-server.ts`.
//!
//! A *controller* connects without a `tid` and is told its `clientId`. An *app client* connects with
//! `?tid=<controller id>` and attaches to that controller. The relay forwards `message` frames between them and
//! never looks inside `data`. See `docs/RESEARCH.md`, section 2.1.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Bytes,
    extract::ws::{CloseFrame, Message, WebSocket},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::{sync::mpsc, task::JoinHandle, time};
use tracing::{debug, info, warn};

/// Sent to an app client when its controller disconnects, and the close code used.
pub const CLOSE_CONTROLLER_DISCONNECTED: u16 = 4000;
/// An app client asked for a controller that does not exist.
pub const CLOSE_CONTROLLER_NOT_FOUND: u16 = 4001;
/// A controller had no app client for too long.
pub const CLOSE_IDLE_TIMEOUT: u16 = 4002;

const CLIENT_ID_BYTES: usize = 4;

#[derive(Clone, Debug)]
pub struct RelayConfig {
    /// Interval of the application-level `{"type":"heartbeat"}` broadcast.
    pub heartbeat: Duration,
    /// Interval of the native WebSocket ping.
    pub ping: Duration,
    /// A connection that misses this many pongs in a row is dropped.
    pub max_missed_pongs: u32,
    /// A controller with no app client for this long is closed. `None` disables it.
    pub idle_timeout: Option<Duration>,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            heartbeat: Duration::from_secs(30),
            ping: Duration::from_secs(10),
            max_missed_pongs: 3,
            idle_timeout: None,
        }
    }
}

/// What the relay wants written to a connection, in order.
enum Out {
    Text(String),
    Close(u16, &'static str),
}

#[derive(Default)]
struct Inner {
    conns: HashMap<String, mpsc::UnboundedSender<Out>>,
    controllers: HashSet<String>,
    /// controller id to the ids of its app clients, in attach order
    clients_of: HashMap<String, Vec<String>>,
    /// app client id to its controller id
    controller_of: HashMap<String, String>,
    idle: HashMap<String, JoinHandle<()>>,
}

pub struct Relay {
    inner: Mutex<Inner>,
    cfg: RelayConfig,
}

impl Relay {
    pub fn new(cfg: RelayConfig) -> Arc<Self> {
        Arc::new(Self { inner: Mutex::new(Inner::default()), cfg })
    }

    /// Broadcasts `{"type":"heartbeat"}` to every connection, forever.
    pub fn spawn_heartbeat(self: &Arc<Self>) -> JoinHandle<()> {
        let relay = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = time::interval(relay.cfg.heartbeat);
            tick.tick().await;
            loop {
                tick.tick().await;
                let inner = relay.inner.lock().unwrap();
                for tx in inner.conns.values() {
                    let _ = tx.send(Out::Text(json!({ "type": "heartbeat" }).to_string()));
                }
            }
        })
    }

    /// Runs one connection until it ends. `tid` is the `tid` (or `targetId`) query parameter.
    pub async fn serve_socket(self: Arc<Self>, socket: WebSocket, tid: Option<String>) {
        let (tx, mut rx) = mpsc::unbounded_channel::<Out>();
        let id = self.on_open(tx, tid);
        let (mut sink, mut stream) = socket.split();

        let mut ping = time::interval(self.cfg.ping);
        ping.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        ping.tick().await;
        let mut missed = 0u32;
        let (mut code, mut reason) = (1006u16, String::new());

        loop {
            tokio::select! {
                out = rx.recv() => match out {
                    Some(Out::Text(text)) => {
                        if sink.send(Message::Text(text.into())).await.is_err() { break; }
                    }
                    Some(Out::Close(c, r)) => {
                        let _ = sink.send(Message::Close(Some(CloseFrame { code: c, reason: r.into() }))).await;
                        code = c;
                        reason = r.to_string();
                        break;
                    }
                    None => break,
                },
                msg = stream.next() => match msg {
                    Some(Ok(Message::Text(text))) => self.on_text(&id, text.as_str()),
                    Some(Ok(Message::Binary(bytes))) => self.on_text(&id, &String::from_utf8_lossy(&bytes)),
                    Some(Ok(Message::Pong(_))) => missed = 0,
                    Some(Ok(Message::Ping(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        match frame {
                            Some(f) => { code = f.code; reason = f.reason.to_string(); }
                            None => code = 1005,
                        }
                        break;
                    }
                    Some(Err(_)) | None => break,
                },
                _ = ping.tick() => {
                    if missed >= self.cfg.max_missed_pongs {
                        warn!("[V4] ping timeout, connection={id} missed={missed}");
                        break;
                    }
                    missed += 1;
                    if sink.send(Message::Ping(Bytes::new())).await.is_err() { break; }
                }
            }
        }
        self.on_close(&id, code, &reason);
    }

    // ---- connection lifecycle ----

    fn on_open(self: &Arc<Self>, tx: mpsc::UnboundedSender<Out>, tid: Option<String>) -> String {
        let mut inner = self.inner.lock().unwrap();
        let id = new_client_id(&inner);
        inner.conns.insert(id.clone(), tx.clone());
        send(&inner, &id, json!({ "type": "hello", "clientId": id }));

        match tid {
            // a connection with a tid is an app client; without one it is a new controller
            Some(tid) => {
                let ok = inner.controllers.contains(&tid) && inner.conns.contains_key(&tid);
                if !ok {
                    warn!("[V4] app client {id} rejected: controller {tid} not found");
                    send(&inner, &id, json!({ "type": "error", "code": "controller_not_found" }));
                    let _ = tx.send(Out::Close(CLOSE_CONTROLLER_NOT_FOUND, "controller_not_found"));
                    return id;
                }
                inner.clients_of.entry(tid.clone()).or_default().push(id.clone());
                inner.controller_of.insert(id.clone(), tid.clone());
                if let Some(h) = inner.idle.remove(&tid) { h.abort(); }
                send(&inner, &id, json!({ "type": "controller_attached", "clientId": tid }));
                send(&inner, &tid, json!({ "type": "client_attached", "clientId": id }));
                let total = inner.clients_of.get(&tid).map_or(0, Vec::len);
                info!("[V4] app client {id} attached to controller {tid}, total={total}");
            }
            None => {
                inner.controllers.insert(id.clone());
                inner.clients_of.insert(id.clone(), Vec::new());
                self.start_idle(&mut inner, &id);
                info!("[V4] controller {id} connected");
            }
        }
        id
    }

    fn on_text(self: &Arc<Self>, id: &str, text: &str) {
        let Ok(Value::Object(msg)) = serde_json::from_str::<Value>(text) else {
            warn!("[V4] invalid JSON from {id}");
            return;
        };
        let inner = self.inner.lock().unwrap();
        match msg.get("type").and_then(Value::as_str) {
            Some("pong") => {}
            Some("ping") => {
                let ts = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
                send(&inner, id, json!({ "type": "pong", "ts": ts }));
            }
            Some("message") => self.route(&inner, id, &msg),
            other => debug!("[V4] ignoring frame type {:?} from {id}", other),
        }
    }

    /// Forwards a `message` frame. Controllers address an app by `clientId`; apps always reach their controller.
    fn route(&self, inner: &Inner, id: &str, msg: &Map<String, Value>) {
        let with_data = |mut frame: Map<String, Value>| {
            if let Some(data) = msg.get("data") { frame.insert("data".into(), data.clone()); }
            Value::Object(frame)
        };

        if inner.controllers.contains(id) {
            let Some(target) = msg.get("clientId").and_then(Value::as_str) else {
                warn!("[V4] controller {id} sent a message without clientId");
                send(inner, id, json!({ "type": "error", "code": "bad_request", "message": "message.clientId is required" }));
                return;
            };
            let attached = inner.clients_of.get(id).is_some_and(|apps| apps.iter().any(|a| a == target));
            if attached && inner.conns.contains_key(target) {
                let mut frame = Map::new();
                frame.insert("type".into(), "message".into());
                send(inner, target, with_data(frame));
            } else {
                warn!("[V4] controller {id} addressed unknown app client {target}");
                send(inner, id, json!({ "type": "error", "code": "client_not_found", "clientId": target }));
            }
            return;
        }

        match inner.controller_of.get(id) {
            Some(controller) if inner.conns.contains_key(controller) => {
                let mut frame = Map::new();
                frame.insert("type".into(), "message".into());
                frame.insert("clientId".into(), id.into());
                send(inner, controller, with_data(frame));
            }
            _ => warn!("[V4] app client {id} has no controller"),
        }
    }

    fn on_close(self: &Arc<Self>, id: &str, code: u16, reason: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.conns.remove(id);

        if inner.controllers.remove(id) {
            // a controller going away takes all of its app clients with it, so none are left orphaned
            if let Some(h) = inner.idle.remove(id) { h.abort(); }
            let apps = inner.clients_of.remove(id).unwrap_or_default();
            for app in &apps {
                inner.controller_of.remove(app);
                send(&inner, app, json!({ "type": "controller_disconnected", "clientId": id }));
                if let Some(tx) = inner.conns.get(app) {
                    let _ = tx.send(Out::Close(CLOSE_CONTROLLER_DISCONNECTED, "controller_disconnected"));
                }
            }
            info!("[V4] controller {id} disconnected code={code} reason={reason:?} kicked={}", apps.len());
            return;
        }

        if let Some(controller) = inner.controller_of.remove(id) {
            let empty = {
                let apps = inner.clients_of.entry(controller.clone()).or_default();
                apps.retain(|a| a != id);
                apps.is_empty()
            };
            if inner.conns.contains_key(&controller) {
                send(&inner, &controller, json!({ "type": "client_disconnected", "clientId": id }));
                if empty { self.start_idle(&mut inner, &controller); }
            }
            info!("[V4] app client {id} disconnected from {controller} code={code} reason={reason:?}");
        }
    }

    /// A controller with no app client is closed after the idle timeout, if one is configured.
    fn start_idle(self: &Arc<Self>, inner: &mut Inner, controller: &str) {
        let Some(after) = self.cfg.idle_timeout else { return };
        if let Some(h) = inner.idle.remove(controller) { h.abort(); }
        let relay = Arc::clone(self);
        let id = controller.to_string();
        let handle = tokio::spawn(async move {
            time::sleep(after).await;
            let mut inner = relay.inner.lock().unwrap();
            inner.idle.remove(&id);
            if inner.conns.contains_key(&id) {
                warn!("[V4] controller {id} idle timeout");
                send(&inner, &id, json!({ "type": "idle_timeout" }));
                if let Some(tx) = inner.conns.get(&id) {
                    let _ = tx.send(Out::Close(CLOSE_IDLE_TIMEOUT, "idle_timeout"));
                }
            }
        });
        inner.idle.insert(controller.to_string(), handle);
    }
}

fn send(inner: &Inner, id: &str, frame: Value) {
    if let Some(tx) = inner.conns.get(id) {
        let _ = tx.send(Out::Text(frame.to_string()));
    }
}

/// A short random hex id that is unique among the live connections.
fn new_client_id(inner: &Inner) -> String {
    loop {
        let bytes: [u8; CLIENT_ID_BYTES] = rand::random();
        let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        if !inner.conns.contains_key(&id) {
            return id;
        }
    }
}
