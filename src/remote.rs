//! Remote access: the address the pairing code gives while it is switched on.
//!
//! The console does not listen anywhere new for this. The page is already put on the tailnet by `tailscale serve` (for example
//! `https://host.tailnet.ts.net:4000/`, which forwards to `127.0.0.1:4000` and supplies the certificate), so remote access only has
//! to say which address the DG-LAB app should be given: `wss://host.tailnet.ts.net:4000/v4`. The address is found by asking
//! Tailscale which Serve entry forwards to this console's port, or taken from `remoteUrl` in `config.json` if that is set.

use std::{sync::Arc, time::Duration};

use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::{sync::{mpsc, watch}, task::JoinHandle};
use tracing::{info, warn};

use crate::engine::{EngineMsg, RemoteStatus};

/// Where the DG-LAB app and a browser reach this console from outside.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    /// What the app connects to, without the pairing id: `wss://host.tailnet.ts.net:4000/v4`.
    pub ws_base: String,
    /// The page: `https://host.tailnet.ts.net:4000/`.
    pub page: String,
    /// `host.tailnet.ts.net:4000`, for showing.
    pub host: String,
}

/// Finds the route. Called again each time it is looked at, so a change to Tailscale Serve is noticed.
pub type Resolver = Arc<dyn Fn() -> BoxFuture<'static, Result<Route, String>> + Send + Sync>;

#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How soon to look again when there is no route yet (Tailscale may not be up).
    pub retry: Duration,
    /// How often to check that a route found is still there.
    pub recheck: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self { retry: Duration::from_secs(10), recheck: Duration::from_secs(60) }
    }
}

/// How long `tailscale serve status` may take before it is given up on.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(4);

fn route(secure: bool, host_port: &str) -> Route {
    Route {
        ws_base: format!("{}://{host_port}/v4", if secure { "wss" } else { "ws" }),
        page: format!("{}://{host_port}/", if secure { "https" } else { "http" }),
        host: host_port.to_string(),
    }
}

/// A route from an address typed into `config.json`: `https://host.tailnet.ts.net:4000`, `wss://...`, `http://...`, or just a host
/// (taken as `https`). A path is ignored.
pub fn route_from_url(url: &str) -> Result<Route, String> {
    let url = url.trim();
    let (secure, rest) = match url.split_once("://") {
        Some(("https" | "wss", rest)) => (true, rest),
        Some(("http" | "ws", rest)) => (false, rest),
        Some((other, _)) => return Err(format!("remoteUrl in config.json has a scheme this cannot use ({other}); use https, wss, http or ws.")),
        None => (true, url),
    };
    let host_port = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host_port.is_empty() || host_port.contains(char::is_whitespace) {
        return Err("remoteUrl in config.json is not an address (expected something like https://host.tailnet.ts.net:4000).".into());
    }
    Ok(route(secure, host_port))
}

/// Whether a Serve proxy target (`http://127.0.0.1:4000`, `localhost:4000`...) is this console.
fn proxies_to(target: &str, port: u16) -> bool {
    let rest = target.split_once("://").map_or(target, |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or("");
    let Some((host, p)) = authority.rsplit_once(':') else { return false };
    matches!(host, "127.0.0.1" | "localhost" | "[::1]") && p.parse::<u16>().ok() == Some(port)
}

/// The route from `tailscale serve status --json`: the entry whose `/` forwards to this console's port. If several do, the one on
/// the same port as the console is preferred, then the lowest.
pub fn route_from_serve(json: &str, port: u16) -> Result<Route, String> {
    let none = || {
        format!("No Tailscale Serve entry forwards to this console (port {port}). To add one, run: tailscale serve --bg --https={port} http://127.0.0.1:{port}")
    };
    let v: Value = if json.trim().is_empty() { Value::Null } else { serde_json::from_str(json).map_err(|e| format!("Could not read what Tailscale Serve said: {e}"))? };
    // the saved entries, and any a `tailscale serve` left running in a terminal
    let mut sets: Vec<&Value> = vec![&v];
    if let Some(fg) = v.get("Foreground").and_then(Value::as_object) {
        sets.extend(fg.values());
    }
    let mut found: Vec<(u16, bool, String)> = Vec::new();
    for set in sets {
        let Some(web) = set.get("Web").and_then(Value::as_object) else { continue };
        for (host_port, cfg) in web {
            let Some(target) = cfg.pointer("/Handlers/~1/Proxy").and_then(Value::as_str) else { continue };
            let Some(entry_port) = host_port.rsplit_once(':').and_then(|(_, p)| p.parse::<u16>().ok()) else { continue };
            if !proxies_to(target, port) {
                continue;
            }
            let on = |kind: &str| set.pointer(&format!("/TCP/{entry_port}/{kind}")).and_then(Value::as_bool) == Some(true);
            if on("HTTPS") {
                found.push((entry_port, true, host_port.clone()));
            } else if on("HTTP") {
                found.push((entry_port, false, host_port.clone()));
            }
        }
    }
    found.sort_by_key(|(p, secure, _)| (*p != port, !*secure, *p));
    found.first().map(|(_, secure, hp)| route(*secure, hp)).ok_or_else(none)
}

/// The route as the console finds it: from `remoteUrl` if that is set, else by asking `tailscale serve status`.
pub fn tailscale_resolver(port: u16, remote_url: Option<String>) -> Resolver {
    Arc::new(move || {
        let remote_url = remote_url.clone();
        Box::pin(async move {
            if let Some(url) = remote_url.filter(|u| !u.trim().is_empty()) {
                return route_from_url(&url);
            }
            let mut cmd = tokio::process::Command::new("tailscale");
            cmd.args(["serve", "status", "--json"]).kill_on_drop(true).stdin(std::process::Stdio::null());
            let out = match tokio::time::timeout(COMMAND_TIMEOUT, cmd.output()).await {
                Err(_) => return Err("Tailscale did not answer in time.".into()),
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err("The tailscale command was not found, so the console cannot see Tailscale Serve. Put the address in config.json as remoteUrl (for example \"https://host.tailnet.ts.net:4000\").".into());
                }
                Ok(Err(e)) => return Err(format!("Could not run tailscale: {e}")),
                Ok(Ok(out)) => out,
            };
            if !out.status.success() {
                let why = String::from_utf8_lossy(&out.stderr);
                return Err(format!("Tailscale said: {}", why.lines().next().unwrap_or("it failed").trim()));
            }
            route_from_serve(&String::from_utf8_lossy(&out.stdout), port)
        })
    })
}

/// Follows the switch: while it is on, finds the route (and keeps checking it), and tells the engine what it found.
pub fn spawn(mut want: watch::Receiver<bool>, engine: mpsc::UnboundedSender<EngineMsg>, resolve: Resolver, timing: Timing) -> JoinHandle<()> {
    tokio::spawn(async move {
        // what the engine was last told, so a timed check that finds the same thing again stays quiet. A change of the switch always
        // gets an answer: the engine forgets the address when the switch goes off, and the switch can go off and on again before
        // this has seen it off, so "the same as last time" would leave the engine with nothing.
        let mut told: Option<RemoteStatus> = None;
        loop {
            let on = *want.borrow_and_update();
            let mut status = RemoteStatus::default();
            let mut wait = None;
            if on {
                match resolve().await {
                    Ok(r) => {
                        wait = Some(timing.recheck);
                        status.route = Some(r);
                    }
                    Err(note) => {
                        wait = Some(timing.retry);
                        status.note = Some(note);
                    }
                }
            }
            // it may have been switched off while that was being looked up
            if *want.borrow() == on {
                if told.as_ref() != Some(&status) {
                    match (&status.route, &status.note) {
                        (Some(r), _) => info!("remote access on: the pairing code gives {}", r.ws_base),
                        (_, Some(n)) => warn!("remote access is on but not working: {n}"),
                        _ => info!("remote access off"),
                    }
                    told = Some(status.clone());
                    if engine.send(EngineMsg::Remote(status)).is_err() {
                        break;
                    }
                }
            } else {
                continue;
            }
            tokio::select! {
                r = want.changed() => {
                    if r.is_err() {
                        break;
                    }
                    told = None;
                }
                _ = tokio::time::sleep(wait.unwrap_or_default()), if wait.is_some() => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `tailscale serve status --json` printed on the machine this was written for, trimmed to the entries that matter.
    const SERVE: &str = r#"{
      "TCP": { "18789": {"HTTPS": true}, "4000": {"HTTPS": true}, "4100": {"HTTPS": true}, "8443": {"HTTPS": true} },
      "Web": {
        "veda-terminal.ermine-fiordland.ts.net:18789": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:18789"}}},
        "veda-terminal.ermine-fiordland.ts.net:4000": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:4000"}}},
        "veda-terminal.ermine-fiordland.ts.net:8443": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:8080"}}}
      },
      "Foreground": { "380c9cbfc1aaea45": {
        "TCP": { "443": {"HTTPS": true} },
        "Web": { "veda-terminal.ermine-fiordland.ts.net:443": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:4000"}}} } } }
    }"#;

    #[test]
    fn the_serve_entry_that_forwards_to_the_console_gives_the_wss_address() {
        let r = route_from_serve(SERVE, 4000).unwrap();
        assert_eq!(r.ws_base, "wss://veda-terminal.ermine-fiordland.ts.net:4000/v4", "the entry on the console's own port wins over the other that forwards to it");
        assert_eq!(r.page, "https://veda-terminal.ermine-fiordland.ts.net:4000/");
        assert_eq!(r.host, "veda-terminal.ermine-fiordland.ts.net:4000");
    }

    #[test]
    fn a_console_on_another_port_finds_its_own_entry_and_a_port_nothing_forwards_to_finds_none() {
        assert_eq!(route_from_serve(SERVE, 8080).unwrap().host, "veda-terminal.ermine-fiordland.ts.net:8443");
        let err = route_from_serve(SERVE, 5555).unwrap_err();
        assert!(err.contains("port 5555") && err.contains("tailscale serve --bg --https=5555 http://127.0.0.1:5555"), "{err}");
    }

    #[test]
    fn a_foreground_entry_counts_and_plain_http_gives_ws() {
        let only_fg = r#"{ "Foreground": { "x": { "TCP": {"443": {"HTTPS": true}}, "Web": {"h.ts.net:443": {"Handlers": {"/": {"Proxy": "http://localhost:4000"}}}} } } }"#;
        assert_eq!(route_from_serve(only_fg, 4000).unwrap().ws_base, "wss://h.ts.net:443/v4");
        let http = r#"{ "TCP": {"4000": {"HTTP": true}}, "Web": {"h.ts.net:4000": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:4000"}}}} }"#;
        let r = route_from_serve(http, 4000).unwrap();
        assert_eq!((r.ws_base.as_str(), r.page.as_str()), ("ws://h.ts.net:4000/v4", "http://h.ts.net:4000/"));
    }

    #[test]
    fn only_an_entry_for_the_root_that_points_at_this_machine_counts() {
        let other_path = r#"{ "TCP": {"4000": {"HTTPS": true}}, "Web": {"h.ts.net:4000": {"Handlers": {"/app": {"Proxy": "http://127.0.0.1:4000"}}}} }"#;
        assert!(route_from_serve(other_path, 4000).is_err(), "the page lives at /, so a handler for another path is no use");
        let elsewhere = r#"{ "TCP": {"4000": {"HTTPS": true}}, "Web": {"h.ts.net:4000": {"Handlers": {"/": {"Proxy": "http://192.168.1.50:4000"}}}} }"#;
        assert!(route_from_serve(elsewhere, 4000).is_err(), "an entry that forwards to another machine is not this console");
        let no_scheme_listed = r#"{ "Web": {"h.ts.net:4000": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:4000"}}}} }"#;
        assert!(route_from_serve(no_scheme_listed, 4000).is_err(), "without a TCP entry it is not known whether it is https or http");
    }

    #[test]
    fn nothing_served_and_unreadable_answers_are_said_plainly() {
        assert!(route_from_serve("", 4000).unwrap_err().contains("No Tailscale Serve entry"));
        assert!(route_from_serve("{}", 4000).unwrap_err().contains("No Tailscale Serve entry"));
        assert!(route_from_serve("not json", 4000).unwrap_err().starts_with("Could not read what Tailscale Serve said"));
    }

    fn fixed_route() -> Resolver {
        Arc::new(|| Box::pin(async { route_from_url("https://h.ts.net:4000") }))
    }

    async fn next_remote(rx: &mut mpsc::UnboundedReceiver<EngineMsg>) -> Option<RemoteStatus> {
        match tokio::time::timeout(Duration::from_millis(800), rx.recv()).await {
            Ok(Some(EngineMsg::Remote(s))) => Some(s),
            _ => None,
        }
    }

    #[tokio::test]
    async fn every_switch_on_is_answered_even_when_the_switch_went_off_and_on_unseen() {
        // The engine forgets the address when the switch goes off, so each time it goes on the engine has to be told again, even if
        // the lookup never saw it off and finds just what it found before.
        let (want, follow) = watch::channel(true);
        let (tx, mut rx) = mpsc::unbounded_channel();
        spawn(follow, tx, fixed_route(), Timing { retry: Duration::from_secs(60), recheck: Duration::from_secs(60) });
        assert!(next_remote(&mut rx).await.is_some_and(|s| s.route.is_some()), "the first answer");

        // this runtime does not run the lookup between two sends, so it sees only that the switch is on
        want.send(false).unwrap();
        want.send(true).unwrap();
        assert!(next_remote(&mut rx).await.is_some_and(|s| s.route.is_some()), "an answer after the switch went off and on");
    }

    #[tokio::test]
    async fn a_check_that_finds_the_same_thing_again_stays_quiet() {
        let (_want, follow) = watch::channel(true);
        let (tx, mut rx) = mpsc::unbounded_channel();
        spawn(follow, tx, fixed_route(), Timing { retry: Duration::from_millis(20), recheck: Duration::from_millis(20) });
        assert!(next_remote(&mut rx).await.is_some());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(rx.try_recv().is_err(), "ten checks found the same address, and the engine was not told ten times");
    }

    #[test]
    fn an_address_in_the_config_is_used_as_written() {
        assert_eq!(route_from_url("https://h.ts.net:4000/").unwrap().ws_base, "wss://h.ts.net:4000/v4");
        assert_eq!(route_from_url(" wss://h.ts.net:4000/v4?x=1 ").unwrap().page, "https://h.ts.net:4000/");
        assert_eq!(route_from_url("h.ts.net:4000").unwrap().ws_base, "wss://h.ts.net:4000/v4", "a bare host is taken as https");
        assert_eq!(route_from_url("http://h.ts.net:4000").unwrap().ws_base, "ws://h.ts.net:4000/v4");
        assert!(route_from_url("ftp://h.ts.net").unwrap_err().contains("ftp"));
        assert!(route_from_url("https://").is_err() && route_from_url("a b").is_err());
    }
}
