use std::{
    sync::Arc,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use clap::Parser;
use dg_lab_websocket_rs::{
    config::{ConfigDir, OverrideMode},
    controller,
    engine::{self, Engine, EngineMsg, Pairing},
    pawprint::{
        backend::Backend,
        manager::{self, PawCmd, Timing},
        sim,
    },
    logging::RotatingLog,
    net,
    relay::{Relay, RelayConfig},
    remote,
    store::{Library, load_workspace},
    web::{self, AppState},
};
use tokio::{
    net::TcpListener,
    sync::{mpsc, watch},
};
use tracing::{info, warn};
use tracing_subscriber::{EnvFilter, Registry, fmt, prelude::*, reload};

/// A logging layer that can be added after start-up, once the config (and so the log sizes) has been read.
type BoxedLayer = Box<dyn tracing_subscriber::Layer<Registry> + Send + Sync + 'static>;

/// A web console for the DG-LAB Coyote 3.0, driven over the DG-LAB app's V4 socket protocol.
///
/// Everything is saved in ~/.config/dg-lab-websocket/. Settings given here apply to this run only; the max intensity
/// and the UI preferences are changed in the page and saved in config.json.
#[derive(Parser, Debug)]
#[command(version)]
struct Cli {
    /// Where settings and saved files live. Default: $XDG_CONFIG_HOME/dg-lab-websocket, else ~/.config/dg-lab-websocket.
    #[arg(long, env = "DGLAB_CONFIG_DIR")]
    config_dir: Option<PathBuf>,
    /// Port to listen on (default from config.json: 4000).
    #[arg(long, env = "PORT")]
    port: Option<u16>,
    /// Address to listen on; repeat for several. "wifi" means the Wi-Fi interface's address.
    #[arg(long)]
    bind: Vec<String>,
    /// The host the app should connect to, if it is not the Wi-Fi address.
    #[arg(long)]
    public_host: Option<String>,
    /// Use another V4 relay instead of the built-in one, for example wss://host/v4.
    #[arg(long)]
    relay_url: Option<String>,
    /// Highest level the controller will ever ask for (1 to 200) for this run.
    #[arg(long)]
    max_intensity: Option<u32>,
    /// How overrides change the level: "temp" (the app's temporary intensity) or "step" (level steps up and back).
    #[arg(long, value_parser = ["temp", "step"])]
    override_mode: Option<String>,
    /// Where the log files go (default ~/.logs/dg-lab-websocket). They rotate and never take more than 500 MB in all.
    #[arg(long, env = "DGLAB_LOG_DIR")]
    log_dir: Option<PathBuf>,
    /// Do not look for or connect to Pawprints over Bluetooth.
    #[arg(long)]
    no_bluetooth: bool,
    /// Use two simulated Pawprints instead of Bluetooth, for trying the page without the hardware.
    #[arg(long)]
    sim_pawprint: bool,
}

fn default_log_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".logs").join("dg-lab-websocket"))
}

/// Turns a configured bind entry into an address.
fn resolve_bind(entry: &str, port: u16, wifi: &Option<net::WifiInfo>) -> Option<SocketAddr> {
    let ip: IpAddr = match entry {
        "wifi" => IpAddr::V4(wifi.as_ref()?.ip),
        "loopback" | "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        other => other.parse().ok()?,
    };
    Some(SocketAddr::new(ip, port))
}

/// Waits for Ctrl-C, or for SIGTERM, which is how systemd and `kill` ask a program to stop. Either way the program then saves
/// where you left off.
async fn shutdown_signal() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
        return;
    }
    tokio::signal::ctrl_c().await.ok();
}

#[tokio::main]
async fn main() -> Result<()> {
    // The terminal logger starts now, so anything that goes wrong while reading the config is shown. The file logger is
    // added below once the config has said how big the files may be. Both use the same filter (RUST_LOG, default info).
    let (file_slot, file_handle) = reload::Layer::new(None::<BoxedLayer>);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::registry().with(file_slot).with(fmt::layer().with_target(false)).with(filter).init();
    let cli = Cli::parse();

    let dir = ConfigDir::resolve(cli.config_dir)?;
    dir.ensure()?;
    // `saved` is what config.json holds; `cfg` adds this run's command-line settings, which are never written back
    let mut saved = dir.load_config();
    let mut cfg = saved.clone();
    if let Some(p) = cli.port {
        cfg.port = p;
    }
    if !cli.bind.is_empty() {
        cfg.bind = cli.bind;
    }
    if let Some(h) = cli.public_host {
        cfg.public_host = Some(h);
    }
    if let Some(u) = cli.relay_url {
        cfg.relay_url = Some(u);
    }
    if let Some(m) = cli.max_intensity {
        cfg.max_intensity = m;
    }
    match cli.override_mode.as_deref() {
        Some("step") => cfg.override_mode = OverrideMode::Step,
        Some("temp") => cfg.override_mode = OverrideMode::Temp,
        _ => {}
    }
    cfg.sanitize();

    // log files: rotated by size, and never more than the configured total (500 MB unless config.json says otherwise)
    let log_note = match cli.log_dir.or_else(default_log_dir) {
        Some(log_dir) => match RotatingLog::open(&log_dir, cfg.log.max_file_bytes(), cfg.log.max_total_bytes()) {
            Ok(log) => {
                let layer: BoxedLayer = Box::new(fmt::layer().with_ansi(false).with_target(false).with_writer(log.clone()));
                match file_handle.reload(Some(layer)) {
                    Ok(()) => {
                        info!("logging to {} (files of up to {} MB, never more than {} MB in all)", log.dir().display(), cfg.log.max_file_mb, cfg.log.max_total_mb);
                        format!("{} (rotating, at most {} MB)", log.dir().display(), cfg.log.max_total_mb)
                    }
                    Err(e) => format!("off: {e}"),
                }
            }
            Err(e) => {
                warn!("file logging is off: cannot use {}: {e}", log_dir.display());
                format!("off: cannot use {}", log_dir.display())
            }
        },
        None => "off: no home directory".to_string(),
    };

    let (library, index_changed) = Library::load(&dir, &cfg.library);
    if index_changed {
        saved.library = library.index();
        dir.save_config(&saved).context("updating the index in config.json")?;
    }
    let workspace = load_workspace(&dir);

    // listen on the Wi-Fi address and loopback (or whatever was asked for)
    let wifi = net::detect_wifi();
    match &wifi {
        Some(w) => info!("Wi-Fi interface {} at {}", w.iface, w.ip),
        None => warn!("no Wi-Fi interface found; the pairing address will not be reachable from a phone (use --public-host)"),
    }
    let mut listeners = Vec::new();
    for entry in &cfg.bind {
        let Some(addr) = resolve_bind(entry, cfg.port, &wifi) else {
            warn!("cannot listen on {entry:?}: no such address");
            continue;
        };
        match TcpListener::bind(addr).await {
            Ok(l) => listeners.push((addr, l)),
            Err(e) => warn!("cannot listen on {addr}: {e}"),
        }
    }
    anyhow::ensure!(!listeners.is_empty(), "could not listen on any address; check --bind and that port {} is free", cfg.port);

    // the app-facing address, and where our own controller connects
    let host = cfg.public_host.clone().or_else(|| wifi.as_ref().map(|w| w.ip.to_string()));
    let relay_path = "/v4";
    let (app_base, controller_url) = match &cfg.relay_url {
        Some(u) => (u.split('?').next().unwrap_or(u).to_string(), u.clone()),
        None => {
            let local = listeners[0].0;
            let local_host = if local.ip().is_unspecified() { Ipv4Addr::LOCALHOST.to_string() } else { local.ip().to_string() };
            (
                format!("ws://{}:{}{}", host.clone().unwrap_or_else(|| local_host.clone()), cfg.port, relay_path),
                format!("ws://{}:{}{}", local_host, local.port(), relay_path),
            )
        }
    };

    let relay = Relay::new(RelayConfig { idle_timeout: (cfg.idle_timeout_secs > 0).then(|| Duration::from_secs(cfg.idle_timeout_secs)), ..RelayConfig::default() });
    relay.spawn_heartbeat();

    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let pairing = Pairing { ws_base: app_base, iface: wifi.as_ref().map(|w| w.iface.clone()).unwrap_or_default(), ip: host.clone().unwrap_or_default() };
    let (mut engine_state, handle, engine_rx) = Engine::new(cfg.clone(), saved, dir.clone(), library, &workspace, pairing, out_tx, Instant::now());
    // remote access over Tailscale follows a switch the engine owns; another relay (--relay-url) is somewhere else, so the address
    // it would give is not ours to speak for
    let remote_switch = cfg.relay_url.is_none().then(|| {
        let (want, follow) = watch::channel(cfg.remote);
        engine_state.set_remote_link(want);
        follow
    });
    let engine_task = engine::spawn(engine_state, engine_rx);
    tokio::spawn(controller::run(controller_url, handle.tx.clone(), out_rx));

    // the Pawprints: over Bluetooth, or simulated, or not at all
    let paw_backend: Option<Arc<dyn Backend>> = if cli.no_bluetooth {
        None
    } else if cli.sim_pawprint {
        info!("Pawprints: simulated (two of them, switched on)");
        Some(Arc::new(sim::SimBackend::new(sim::demo_world())))
    } else {
        #[cfg(feature = "bluetooth")]
        {
            Some(Arc::new(dg_lab_websocket_rs::pawprint::ble::BleBackend::new()))
        }
        #[cfg(not(feature = "bluetooth"))]
        {
            info!("Pawprints: this build has no Bluetooth support (use --sim-pawprint to try the page)");
            None
        }
    };
    let paw = paw_backend.map(|b| manager::spawn(dir.clone(), b, Timing::default(), Some(manager::Console { tx: handle.tx.clone(), state: handle.latest.clone() })));

    let app = web::router(AppState { relay, engine: handle.clone(), paw: paw.clone() });
    if let Some(follow) = remote_switch {
        remote::spawn(follow, handle.tx.clone(), remote::tailscale_resolver(cfg.port, cfg.remote_url.clone()), remote::Timing::default());
    }
    let page_host = host.clone().unwrap_or_else(|| "localhost".into());
    for (addr, listener) in listeners {
        info!("listening on http://{addr}/");
        let app = app.clone();
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await {
                warn!("server on {addr} stopped: {e}");
            }
        });
    }

    println!();
    println!("  Coyote console is running.");
    println!("  Open  http://{}:{}/", page_host, cfg.port);
    println!("  Saved in {}", dir.path.display());
    println!("  Logs     {log_note}");
    println!("  Max intensity {} (change it in Settings in the page)", cfg.max_intensity);
    println!();

    shutdown_signal().await;
    info!("shutting down");
    if let Some(p) = &paw {
        let _ = p.tx.send(PawCmd::Shutdown);
    }
    let _ = handle.tx.send(EngineMsg::Shutdown);
    let _ = tokio::time::timeout(Duration::from_secs(2), engine_task).await;
    Ok(())
}
