//! A simulated DG-LAB app with a Coyote 3.0 (or 2.0) behind it, for testing without the box. Run several, each with its
//! own slot ID, to stand in for several phones and boxes.
//!
//! It speaks the app side of the V4 protocol: it announces its device when it is attached, applies level steps (with a
//! soft limit of its own), plays queued pulse frames at one per 100 ms, and answers requests the way the real app does:
//! one-shot tasks at once, pulse tasks when they finish, cleared tasks as `cleared`. Frames are checked against the
//! hardware's limits, so a frame the box would discard is reported as an error.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::time;
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// The slot ID a simulated box announces unless it is given another.
pub const SLOT: &str = "slot-0";

#[derive(Debug)]
pub struct SimState {
    /// The ID the app gives the box.
    pub slot: String,
    /// `COYOTE_030` or `COYOTE_020`: a 2.0 takes three-byte frames marked `ver: 2`, and reports no circuit status.
    pub kind: &'static str,
    /// Each channel's own level.
    pub level: [u32; 2],
    /// The temporary change in effect, added to the level.
    pub temp: [i32; 2],
    /// The box's soft limit: the level can never be above it.
    pub soft: [u32; 2],
    pub battery: u8,
    /// The limit the app reports for each channel (`intensityMax`); the app holds the level to it.
    pub caps: [Option<u32>; 2],
    /// A circuit status to report for a channel instead of the usual one (see `circuit`).
    pub circuit_override: [Option<u8>; 2],
    /// Buttons tapped in the app that have not been sent yet (numbers 0 to 9).
    pub taps: Vec<u8>,
    /// Every request received: (method, data).
    pub log: Vec<(String, Value)>,
    /// Frames the box has played, per channel.
    pub played: [Vec<String>; 2],
    /// Frames still waiting to be played.
    pub queued: [usize; 2],
    pub clears: [u32; 2],
    pub attached: bool,
    /// Frames that were out of range for the hardware.
    pub bad_frames: u32,
}

impl SimState {
    pub fn new() -> Self {
        Self { slot: SLOT.into(), kind: "COYOTE_030", level: [0, 0], temp: [0, 0], soft: [200, 200], battery: 82, caps: [None, None], circuit_override: [None, None], taps: Vec::new(), log: Vec::new(), played: [Vec::new(), Vec::new()], queued: [0, 0], clears: [0, 0], attached: false, bad_frames: 0 }
    }

    /// What the box is actually outputting for a channel.
    pub fn output(&self, ch: usize) -> u32 {
        (self.level[ch] as i64 + self.temp[ch] as i64).clamp(0, self.soft[ch].min(self.caps[ch].unwrap_or(u32::MAX)) as i64) as u32
    }

    /// What the box reports for a channel's output circuit: 0 nothing detected, 1 open, 2 normal, 3 fault, 4 blocked.
    pub fn circuit(&self, ch: usize) -> u8 {
        self.circuit_override[ch].unwrap_or(if self.output(ch) > 0 { 2 } else { 0 })
    }

    /// How many `device.op` requests of this action type were received for a channel.
    pub fn count_ops(&self, action: u64, ch: u64) -> usize {
        self.log.iter().filter(|(m, d)| m == "device.op" && d["t"] == action && d["c"] == ch).count()
    }
}

impl SimState {
    /// A box with another ID, and optionally another kind.
    pub fn with_box(slot: &str, kind: &'static str) -> Self {
        Self { slot: slot.into(), kind, ..Self::new() }
    }

    pub fn is_v2(&self) -> bool {
        self.kind == "COYOTE_020"
    }
}

impl Default for SimState {
    fn default() -> Self {
        Self::new()
    }
}

struct Task {
    req_id: String,
    frames: VecDeque<String>,
}

struct Temp {
    req_id: String,
    left_ms: u64,
}

/// A frame the hardware accepts: 16 hex characters, frequencies 10 to 240, intensities 0 to 100.
pub fn frame_is_valid(f: &str) -> bool {
    if f.len() != 16 || !f.chars().all(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    let b: Vec<u8> = (0..8).map(|i| u8::from_str_radix(&f[i * 2..i * 2 + 2], 16).unwrap_or(255)).collect();
    b[..4].iter().all(|&x| (10..=240).contains(&x)) && b[4..].iter().all(|&x| x <= 100)
}

/// A frame a 2.0 accepts: 6 hex characters, the 24-bit word of X (0 to 31), Y (0 to 1023) and Z (0 to 31), lowest byte first.
pub fn frame_is_valid_v2(f: &str) -> bool {
    if f.len() != 6 || !f.chars().all(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    let b: Vec<u32> = (0..3).map(|i| u32::from_str_radix(&f[i * 2..i * 2 + 2], 16).unwrap_or(0)).collect();
    let w = b[0] | b[1] << 8 | b[2] << 16;
    w >> 20 == 0 // the four top bits are reserved; X, Y and Z fill the rest and cannot be out of range
}

fn device(s: &SimState) -> Value {
    let mut props = json!({ "power": s.battery, "intensityA": s.output(0), "intensityB": s.output(1), "connectState": "connected" });
    if !s.is_v2() {
        props["channelAStatus"] = s.circuit(0).into();
        props["channelBStatus"] = s.circuit(1).into();
    }
    json!({
        "id": 0, "slotId": s.slot, "name": if s.is_v2() { "Coyote 2.0" } else { "Coyote 3.0" }, "type": s.kind,
        "props": props,
        "slotState": { "hasDevice": true, "markLight": "yellow", "channelA": channel_state(s, 0), "channelB": channel_state(s, 1) },
    })
}

/// What the app says about one channel's limits. A channel with no cap reports its hardware limit.
fn channel_state(s: &SimState, ch: usize) -> Value {
    let cap = s.caps[ch].unwrap_or(200);
    json!({ "intensityMax": cap, "isMuted": false, "warmUpScale": 0, "comfortLimit": { "mode": "complex", "absoluteMax": cap, "comfortMax": cap * 8 / 10, "overheat": false, "overheatPercent": 0 } })
}

fn wrap(data: Value) -> Message {
    Message::text(json!({ "type": "message", "data": data }).to_string())
}

/// Connects to a relay as an app (`url` includes `?tid=...`) and behaves like the app until the connection ends.
pub async fn run(url: String, shared: Arc<Mutex<SimState>>, verbose: bool) -> anyhow::Result<()> {
    let (ws, _) = connect_async(url.as_str()).await?;
    let (mut sink, mut stream) = ws.split();
    let mut tasks: [VecDeque<Task>; 2] = [VecDeque::new(), VecDeque::new()];
    let mut temps: [Option<Temp>; 2] = [None, None];
    let mut tick = time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    let mut last_out = [u32::MAX; 2];
    let mut last_circuit = [u8::MAX; 2];

    loop {
        let mut send: Vec<Message> = Vec::new();
        tokio::select! {
            msg = stream.next() => match msg {
                Some(Ok(Message::Text(t))) => {
                    let Ok(v) = serde_json::from_str::<Value>(t.as_str()) else { continue };
                    match v["type"].as_str() {
                        Some("controller_attached") => {
                            let mut s = shared.lock().unwrap();
                            s.attached = true;
                            send.push(wrap(json!({ "t": "ev", "ev": "devices.snapshot", "devices": [device(&s)] })));
                            last_out = [s.output(0), s.output(1)];
                            last_circuit = [s.circuit(0), s.circuit(1)];
                        }
                        Some("controller_disconnected") => return Ok(()),
                        Some("message") => {
                            let mut s = shared.lock().unwrap();
                            handle_request(&v["data"], &mut s, &mut tasks, &mut temps, &mut send, verbose);
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return Ok(()),
                Some(Ok(_)) => {}
            },
            _ = tick.tick() => {
                let mut s = shared.lock().unwrap();
                let slot = s.slot.clone();
                for ch in 0..2 {
                    // one frame per tick, like the box
                    if let Some(task) = tasks[ch].front_mut() {
                        if let Some(f) = task.frames.pop_front() {
                            s.played[ch].push(f);
                        }
                        if task.frames.is_empty() {
                            let id = task.req_id.clone();
                            tasks[ch].pop_front();
                            send.push(wrap(json!({ "t": "resp", "reqId": id, "result": { "type": 0, "reason": "completed", "slotId": slot, "channel": ch } })));
                        }
                    }
                    s.queued[ch] = tasks[ch].iter().map(|t| t.frames.len()).sum();
                    if let Some(t) = temps[ch].as_mut() {
                        t.left_ms = t.left_ms.saturating_sub(100);
                        if t.left_ms == 0 {
                            let id = t.req_id.clone();
                            temps[ch] = None;
                            s.temp[ch] = 0;
                            send.push(wrap(json!({ "t": "resp", "reqId": id, "result": { "type": 4, "reason": "completed", "slotId": slot, "channel": ch } })));
                        }
                    }
                }
                let out = [s.output(0), s.output(1)];
                for n in s.taps.drain(..) {
                    if verbose { println!("[app] button {n} tapped"); }
                    send.push(wrap(json!({ "t": "ev", "ev": "custom.action", "action": n })));
                }
                let circuit = [s.circuit(0), s.circuit(1)];
                if out != last_out || circuit != last_circuit {
                    last_out = out;
                    last_circuit = circuit;
                    if verbose { println!("[box] output A={} B={} circuit A={} B={}", out[0], out[1], circuit[0], circuit[1]); }
                    let mut props = json!({ "intensityA": out[0], "intensityB": out[1] });
                    if !s.is_v2() {
                        props["channelAStatus"] = circuit[0].into();
                        props["channelBStatus"] = circuit[1].into();
                    }
                    send.push(wrap(json!({ "t": "ev", "ev": "slots.patch", "slots": [{ "slotId": slot, "props": props }] })));
                }
            }
        }
        for m in send {
            sink.send(m).await?;
        }
    }
}

fn respond(send: &mut Vec<Message>, id: &str, result: Value) {
    send.push(wrap(json!({ "t": "resp", "reqId": id, "result": result })));
}

fn fail(send: &mut Vec<Message>, id: &str, error: &str) {
    send.push(wrap(json!({ "t": "resp", "reqId": id, "error": error })));
}

fn handle_request(req: &Value, s: &mut SimState, tasks: &mut [VecDeque<Task>; 2], temps: &mut [Option<Temp>; 2], send: &mut Vec<Message>, verbose: bool) {
    if req["t"] != "req" {
        return;
    }
    let (id, method, d) = (req["reqId"].as_str().unwrap_or("").to_string(), req["m"].as_str().unwrap_or("").to_string(), req["data"].clone());
    s.log.push((method.clone(), d.clone()));
    match method.as_str() {
        "devices.get" => respond(send, &id, json!({ "devices": [device(s)] })),
        "ping" => respond(send, &id, json!(0)),
        "device.op.clear" => {
            if d["s"] != s.slot.as_str() {
                return fail(send, &id, "slot_not_found");
            }
            let ch = d["c"].as_u64().unwrap_or(0).min(1) as usize;
            for t in tasks[ch].drain(..) {
                send.push(wrap(json!({ "t": "resp", "reqId": t.req_id, "result": { "type": 0, "reason": "cleared", "slotId": s.slot, "channel": ch } })));
            }
            if let Some(t) = temps[ch].take() {
                s.temp[ch] = 0;
                send.push(wrap(json!({ "t": "resp", "reqId": t.req_id, "result": { "type": 4, "reason": "cleared", "slotId": s.slot, "channel": ch } })));
            }
            s.clears[ch] += 1;
            s.queued[ch] = 0;
            if verbose {
                println!("[box] cleared channel {}", ["A", "B"][ch]);
            }
            respond(send, &id, json!({}));
        }
        "device.op" => {
            if d["s"] != s.slot.as_str() {
                return fail(send, &id, "slot_not_found");
            }
            let ch = d["c"].as_u64().unwrap_or(0).min(1) as usize;
            let name = ["A", "B"][ch];
            let done = json!({ "type": d["t"], "reason": "completed", "slotId": s.slot, "channel": ch });
            match d["t"].as_u64() {
                Some(3) => {
                    let v = d["v"].as_i64().unwrap_or(0);
                    s.level[ch] = (s.level[ch] as i64 + v).clamp(0, s.soft[ch] as i64) as u32;
                    if verbose {
                        println!("[box] channel {name} {v:+} to {}", s.level[ch]);
                    }
                    respond(send, &id, done);
                }
                Some(7) if d["v"] == 0 => {
                    s.level[ch] = 0;
                    if verbose {
                        println!("[box] channel {name} set to 0");
                    }
                    respond(send, &id, done);
                }
                Some(7) => fail(send, &id, "invalid_operate"),
                Some(4) => {
                    let v = d["v"].as_i64().unwrap_or(0) as i32;
                    s.temp[ch] = v;
                    temps[ch] = Some(Temp { req_id: id, left_ms: d["d"].as_u64().unwrap_or(0).max(100) });
                    if verbose {
                        println!("[box] channel {name} temporary {v:+} for {} ms", d["d"]);
                    }
                }
                Some(0) => {
                    let frames: Vec<String> = d["v"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
                    // a 2.0 takes its own frames, marked `ver: 2`, and a 3.0 takes only its own
                    let right_kind = if s.is_v2() { d["ver"] == 2 && frames.iter().all(|f| frame_is_valid_v2(f)) } else { d["ver"].is_null() && frames.iter().all(|f| frame_is_valid(f)) };
                    if frames.is_empty() || !right_kind {
                        s.bad_frames += 1;
                        return fail(send, &id, "invalid_operate");
                    }
                    if verbose {
                        println!("[box] channel {name} queued {} frames", frames.len());
                    }
                    tasks[ch].push_back(Task { req_id: id, frames: frames.into() });
                    s.queued[ch] = tasks[ch].iter().map(|t| t.frames.len()).sum();
                }
                _ => fail(send, &id, "invalid_operate"),
            }
        }
        _ => fail(send, &id, "method_not_found"),
    }
}

/// Starts a simulated app in the background and returns its shared state.
pub fn spawn(url: String) -> (Arc<Mutex<SimState>>, tokio::task::JoinHandle<anyhow::Result<()>>) {
    spawn_with(url, SimState::new())
}

/// As [`spawn`], starting from a prepared state (for example with a limit the app reports).
pub fn spawn_with(url: String, initial: SimState) -> (Arc<Mutex<SimState>>, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let state = Arc::new(Mutex::new(initial));
    let handle = tokio::spawn(run(url, Arc::clone(&state), false));
    (state, handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hardware_limits_are_enforced() {
        assert!(frame_is_valid("0A0A0A0A64646464"));
        assert!(!frame_is_valid("0A0A0A0A65000000"), "intensity 101");
        assert!(!frame_is_valid("090A0A0A00000000"), "frequency 9");
        assert!(!frame_is_valid("F10A0A0A00000000"), "frequency 241");
        assert!(!frame_is_valid("0A0A0A0A0000000"), "short");
        assert!(!frame_is_valid("0A0A0A0A0000000Z"), "not hex");
    }

    #[test]
    fn a_2_0_frame_is_three_bytes() {
        assert!(frame_is_valid_v2("210102"));
        assert!(!frame_is_valid_v2("0A0A0A0A64646464"), "a 3.0 frame");
        assert!(!frame_is_valid_v2("21010Z"), "not hex");
        assert!(!frame_is_valid_v2("2101F2"), "reserved bits set");
    }
}
