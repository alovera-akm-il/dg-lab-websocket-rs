//! A simulated DG-LAB app, so the console can be tried without the box.
//!
//! Start the server, open the page, then scan nothing: copy the pairing address shown under the QR code and run
//!
//! ```text
//! cargo run --example sim_app -- "ws://192.168.1.133:4000/v4?tid=9f3a21c4"
//! ```
//!
//! It prints what the box receives and does: level changes, queued pulses, clears and temporary changes.

use std::sync::{Arc, Mutex};

use dg_lab_websocket_rs::sim::{self, SimState};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let url = args.next().ok_or_else(|| anyhow::anyhow!("usage: sim_app <ws://host:port/v4?tid=...> [soft limit A] [soft limit B]"))?;
    let state = Arc::new(Mutex::new(SimState::new()));
    {
        let mut s = state.lock().unwrap();
        // optional starting levels and the box's own soft limits
        if let Some(a) = args.next().and_then(|v| v.parse().ok()) {
            s.soft[0] = a;
        }
        if let Some(b) = args.next().and_then(|v| v.parse().ok()) {
            s.soft[1] = b;
        }
        s.level = [18, 12];
    }
    println!("[box] connecting to {url}");
    sim::run(url, state, true).await?;
    println!("[box] disconnected");
    Ok(())
}
