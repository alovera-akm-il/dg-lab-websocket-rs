//! Lists the Pawprints the Bluetooth adapter can hear, as the console sees them: `cargo run --example pawprint_scan [seconds]`.
//! `RUST_LOG=debug` also shows every Bluetooth device heard and why it was or was not taken for a Pawprint.

use dg_lab_websocket_rs::pawprint::{backend::Backend, ble::BleBackend};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into())).with_target(false).init();
    let secs: f32 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(5.0);
    println!("Listening for {secs} s (hold a Pawprint's button until the lights alternate white and blue)...");
    match BleBackend::new().scan(secs).await {
        Ok(found) if found.is_empty() => println!("No Pawprint heard."),
        Ok(found) => {
            for f in found {
                println!("Pawprint {}  signal {:?}{}", f.addr, f.rssi, if f.fresh() { "" } else { "  (remembered, not heard now)" });
            }
        }
        Err(e) => println!("Could not look: {e}"),
    }
}
