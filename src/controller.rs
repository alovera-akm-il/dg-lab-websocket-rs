//! The controller's connection to a V4 relay: our own, on loopback, or another one given with `--relay-url`.
//!
//! It turns relay frames into [`NetEvent`]s for the engine, writes the engine's frames to the relay, and reconnects
//! whenever the connection drops. Each connection gets a new controller id, so the pairing code changes with it.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{sync::mpsc, time};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

use crate::engine::{EngineMsg, NetEvent};

const PING_EVERY: Duration = Duration::from_secs(5);
const MAX_MISSED_PONGS: u32 = 3;

/// Connects, relays, and reconnects, forever.
pub async fn run(url: String, engine: mpsc::UnboundedSender<EngineMsg>, mut out: mpsc::UnboundedReceiver<Value>) {
    let mut delay = Duration::from_millis(500);
    loop {
        // frames queued for a connection that is gone must not be sent on the next one
        while out.try_recv().is_ok() {}
        match connect_async(url.as_str()).await {
            Ok((ws, _)) => {
                delay = Duration::from_millis(500);
                info!("connected to the relay at {url}");
                session(ws, &engine, &mut out).await;
                warn!("relay connection closed");
            }
            Err(e) => warn!("cannot reach the relay at {url}: {e}"),
        }
        if engine.send(EngineMsg::Net(NetEvent::Closed)).is_err() {
            return; // the engine has shut down
        }
        time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(5));
    }
}

async fn session<S>(ws: tokio_tungstenite::WebSocketStream<S>, engine: &mpsc::UnboundedSender<EngineMsg>, out: &mut mpsc::UnboundedReceiver<Value>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut sink, mut stream) = ws.split();
    let mut ping = time::interval(PING_EVERY);
    ping.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    ping.tick().await;
    let mut missed = 0u32;

    loop {
        tokio::select! {
            frame = out.recv() => match frame {
                Some(v) => if sink.send(Message::text(v.to_string())).await.is_err() { return },
                None => return,
            },
            msg = stream.next() => match msg {
                Some(Ok(Message::Text(t))) => {
                    let Ok(v) = serde_json::from_str::<Value>(t.as_str()) else { continue };
                    if v["type"] == "pong" { missed = 0; }
                    if let Some(ev) = to_event(&v)
                        && engine.send(EngineMsg::Net(ev)).is_err()
                    {
                        return;
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                Some(Ok(_)) => {}
            },
            _ = ping.tick() => {
                if missed >= MAX_MISSED_PONGS {
                    warn!("the relay stopped answering pings");
                    return;
                }
                missed += 1;
                if sink.send(Message::text(json!({ "type": "ping" }).to_string())).await.is_err() { return; }
            }
        }
    }
}

/// What the engine needs to know about a relay frame, if anything.
fn to_event(v: &Value) -> Option<NetEvent> {
    let id = || v.get("clientId").and_then(Value::as_str).map(str::to_string);
    match v.get("type").and_then(Value::as_str)? {
        "hello" => id().map(NetEvent::Hello),
        "client_attached" => id().map(NetEvent::Attached),
        "client_disconnected" => id().map(NetEvent::Detached),
        "message" => Some(NetEvent::Data { client: id()?, data: v.get("data")?.clone() }),
        "error" => {
            warn!("relay error: {v}");
            None
        }
        "idle_timeout" => {
            warn!("the relay closed this controller for being idle");
            None
        }
        other => {
            debug!("relay frame {other}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_frames_become_events() {
        assert!(matches!(to_event(&json!({ "type": "hello", "clientId": "abc" })), Some(NetEvent::Hello(id)) if id == "abc"));
        assert!(matches!(to_event(&json!({ "type": "client_attached", "clientId": "x" })), Some(NetEvent::Attached(_))));
        assert!(matches!(to_event(&json!({ "type": "client_disconnected", "clientId": "x" })), Some(NetEvent::Detached(_))));
        let m = to_event(&json!({ "type": "message", "clientId": "x", "data": { "t": "resp" } }));
        assert!(matches!(m, Some(NetEvent::Data { ref client, ref data }) if client == "x" && data["t"] == "resp"));
        assert!(to_event(&json!({ "type": "heartbeat" })).is_none());
        assert!(to_event(&json!({ "type": "message", "clientId": "x" })).is_none(), "no data, nothing to say");
    }
}
