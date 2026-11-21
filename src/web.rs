//! The HTTP side: the page and its assets, the pairing QR code, the live feed to the page, and the V4 relay endpoint.

use std::{sync::Arc, time::Duration};

use std::net::SocketAddr;

use axum::{
    Router,
    body::Bytes,
    extract::{ConnectInfo, FromRequest, Request, State, WebSocketUpgrade, ws::Message},
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use rust_embed::RustEmbed;
use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, info, warn};

use crate::{
    engine::{EngineHandle, EngineMsg},
    pawprint::manager::{PawCmd, PawHandle},
    qr,
    relay::Relay,
};

/// The page. In a debug build these are read from `web/` on every request, so edits show up on reload;
/// in a release build they are baked into the binary.
#[derive(RustEmbed)]
#[folder = "web/"]
#[exclude = "README.md"]
struct Assets;

#[derive(Clone)]
pub struct AppState {
    pub relay: Arc<Relay>,
    pub engine: EngineHandle,
    /// The Pawprints, if this run has any support for them.
    pub paw: Option<PawHandle>,
}

/// The page's own routes, and a fallback that serves the page or, for a WebSocket upgrade on any other path, the relay.
///
/// The V4 protocol allows any path (docs/RESEARCH.md, section 3), and the DG-LAB kit's own example uses `/v4/?tid=...`
/// while the reference server's default is `/`. Insisting on one exact path would turn a harmless difference in how the
/// app writes the address into a silent 404, so every upgrade that is not the page's own socket is treated as the relay.
pub fn router(state: AppState) -> Router {
    Router::new().route("/ui/ws", get(ui_ws)).route("/api/qr.svg", get(qr_svg)).fallback(fallback).with_state(state)
}

/// The value of `name` in a URL's query string. The ids are hex, so no decoding is needed.
fn query_param(uri: &Uri, name: &str) -> Option<String> {
    uri.query()?.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
}

async fn fallback(State(s): State<AppState>, req: Request) -> Response {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map_or_else(|| "unknown".to_string(), |c| c.0.to_string());
    let uri = req.uri().clone();
    let is_upgrade = req.headers().get(header::UPGRADE).is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"));
    if !is_upgrade {
        return static_file(&peer, &uri);
    }
    let agent = req.headers().get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("-").to_string();
    // the app uses `tid`; `targetId` is accepted as an alias, as the reference server does
    let tid = query_param(&uri, "tid").or_else(|| query_param(&uri, "targetId"));
    match WebSocketUpgrade::from_request(req, &s).await {
        Ok(ws) => {
            info!("[V4] websocket from {peer} at {} ({}; {agent})", uri.path(), if tid.is_some() { "with a tid, so an app" } else { "no tid, so a controller" });
            ws.on_upgrade(move |socket| s.relay.serve_socket(socket, tid))
        }
        Err(rejection) => {
            warn!("[V4] {peer} asked for a websocket at {} but the handshake was refused: {rejection} ({agent})", uri.path());
            rejection.into_response()
        }
    }
}

/// The live feed: the latest state at once, then every state and tick; commands come back the other way.
async fn ui_ws(State(s): State<AppState>, ConnectInfo(peer): ConnectInfo<SocketAddr>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| async move {
        info!("page connected from {peer}");
        let (mut sink, mut stream) = socket.split();
        // an idle socket (nothing playing) would otherwise go quiet for minutes, which routers and proxies cut
        let mut keepalive = tokio::time::interval(Duration::from_secs(15));
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        keepalive.tick().await;
        // subscribe before reading the latest state, so nothing in between is missed
        let mut events = s.engine.events.subscribe();
        let mut paw_events = s.paw.as_ref().map(|p| p.events.subscribe());
        let first = s.engine.latest.borrow().clone();
        if !first.is_empty() && sink.send(Message::Text(first.to_string().into())).await.is_err() {
            return;
        }
        if let Some(p) = &s.paw {
            let first = p.latest.borrow().clone();
            if !first.is_empty() && sink.send(Message::Text(first.to_string().into())).await.is_err() {
                return;
            }
        }
        loop {
            tokio::select! {
                ev = events.recv() => match ev {
                    Ok(text) => if sink.send(Message::Text(text.to_string().into())).await.is_err() { break },
                    Err(RecvError::Lagged(_)) => {
                        // fell behind: a full state brings the page back up to date
                        let latest = s.engine.latest.borrow().clone();
                        if sink.send(Message::Text(latest.to_string().into())).await.is_err() { break }
                    }
                    Err(RecvError::Closed) => break,
                },
                ev = async { match paw_events.as_mut() { Some(r) => r.recv().await, None => std::future::pending().await } } => match ev {
                    Ok(text) => if sink.send(Message::Text(text.to_string().into())).await.is_err() { break },
                    Err(RecvError::Lagged(_)) => {
                        // fell behind on the live readings: the list is what matters, and the next reading follows at once
                        if let Some(p) = &s.paw {
                            let latest = p.latest.borrow().clone();
                            if sink.send(Message::Text(latest.to_string().into())).await.is_err() { break }
                        }
                    }
                    Err(RecvError::Closed) => paw_events = None,
                },
                msg = stream.next() => match msg {
                    Some(Ok(Message::Text(t))) => match serde_json::from_str::<Value>(t.as_str()) {
                        Ok(v) if PawCmd::is_paw(&v) => match (&s.paw, PawCmd::from_ui(&v)) {
                            (Some(p), Some(cmd)) => { let _ = p.tx.send(cmd); }
                            (None, _) => warn!("page asked for a Pawprint action but this run has no Pawprint support"),
                            (_, None) => warn!("page sent a Pawprint command this program does not understand: {v}"),
                        },
                        Ok(v) => { let _ = s.engine.tx.send(EngineMsg::Ui(v)); }
                        Err(e) => warn!("page sent something that is not JSON: {e}"),
                    },
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                },
                _ = keepalive.tick() => {
                    if sink.send(Message::Ping(Bytes::new())).await.is_err() { break }
                }
            }
        }
        info!("page from {peer} disconnected");
    })
}

/// The pairing QR code for the controller that is connected right now.
async fn qr_svg(State(s): State<AppState>) -> Response {
    let latest = s.engine.latest.borrow().clone();
    let url = serde_json::from_str::<Value>(&latest)
        .ok()
        .and_then(|v| v.pointer("/state/pairing/url").and_then(Value::as_str).map(str::to_string))
        .filter(|u| !u.is_empty());
    let Some(url) = url else {
        return (StatusCode::SERVICE_UNAVAILABLE, "not connected to the relay yet").into_response();
    };
    match qr::svg(&qr::pairing_link(&url)) {
        Ok(svg) => ([(header::CONTENT_TYPE, "image/svg+xml"), (header::CACHE_CONTROL, "no-store")], svg).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("could not draw the QR code: {e}")).into_response(),
    }
}

fn static_file(peer: &str, uri: &Uri) -> Response {
    let path = match uri.path().trim_start_matches('/') {
        "" => "index.html",
        p => p,
    };
    match Assets::get(path) {
        Some(file) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            ([(header::CONTENT_TYPE, mime.as_ref().to_string()), (header::CACHE_CONTROL, "no-cache".to_string())], file.data.into_owned()).into_response()
        }
        None => {
            // the browser asks for /favicon.ico on its own; that is not worth a warning
            if path.ends_with(".ico") { debug!("404 {path} from {peer}") } else { warn!("404: {peer} asked for {} and there is nothing there", uri.path()) }
            (StatusCode::NOT_FOUND, "Not found").into_response()
        }
    }
}
