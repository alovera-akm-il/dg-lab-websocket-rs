//! A simulated Pawprint, for the tests and for working on the page without the hardware (`--sim-pawprint`). It sends the same raw
//! reports a real one does, ten a second, from numbers that can be changed while it runs.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::future::BoxFuture;
use tokio::time::{Interval, MissedTickBehavior, interval};

use super::backend::{Backend, Found, Link, LinkEvent};

#[derive(Clone, Debug)]
pub struct SimDev {
    pub addr: String,
    /// Switched on and advertising. Switched off, it drops a connection and cannot be found.
    pub on: bool,
    pub battery: u8,
    pub rssi: i16,
    pub button: bool,
    pub acc: u8,
    pub x: i8,
    pub y: i8,
    pub z: i8,
    pub volt: u8,
    /// A connection is open to it now.
    pub held: bool,
    /// Set to drop the open connection once.
    pub drop_link: bool,
    /// Connected, but sending nothing (a link that has gone quiet without the system noticing).
    pub stall: bool,
    /// The last commands written to it.
    pub written: Vec<Vec<u8>>,
}

impl SimDev {
    pub fn new(addr: &str) -> Self {
        SimDev { addr: addr.to_string(), on: false, battery: 60, rssi: -72, button: false, acc: 0, x: 1, y: -1, z: 66, volt: 80, held: false, drop_link: false, stall: false, written: Vec::new() }
    }
}

/// The simulated world: what the tests and the demo change.
#[derive(Clone, Default)]
pub struct SimControl(Arc<Mutex<Vec<SimDev>>>);

impl SimControl {
    pub fn new(addrs: &[&str]) -> Self {
        SimControl(Arc::new(Mutex::new(addrs.iter().map(|a| SimDev::new(a)).collect())))
    }

    pub fn with<R>(&self, addr: &str, f: impl FnOnce(&mut SimDev) -> R) -> Option<R> {
        let mut w = self.0.lock().unwrap();
        w.iter_mut().find(|d| d.addr == addr).map(f)
    }

    pub fn power(&self, addr: &str, on: bool) {
        self.with(addr, |d| d.on = on);
    }

    pub fn drop_link(&self, addr: &str) {
        self.with(addr, |d| d.drop_link = true);
    }

    pub fn written(&self, addr: &str) -> Vec<Vec<u8>> {
        self.with(addr, |d| d.written.clone()).unwrap_or_default()
    }
}

pub struct SimBackend {
    world: SimControl,
}

impl SimBackend {
    pub fn new(world: SimControl) -> Self {
        SimBackend { world }
    }
}

impl Backend for SimBackend {
    fn name(&self) -> &'static str {
        "simulator"
    }

    fn scan(&self, secs: f32) -> BoxFuture<'_, Result<Vec<Found>, String>> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs_f32(secs.min(0.05))).await;
            let w = self.world.0.lock().unwrap();
            // a Pawprint another program holds is not heard, as with the real thing
            Ok(w.iter().filter(|d| d.on && !d.held).map(|d| Found { addr: d.addr.clone(), rssi: Some(d.rssi) }).collect())
        })
    }

    fn connect<'a>(&'a self, addr: &'a str) -> BoxFuture<'a, Result<Box<dyn Link>, String>> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let ok = self.world.with(addr, |d| {
                if d.on && !d.held {
                    d.held = true;
                    d.drop_link = false;
                    true
                } else {
                    false
                }
            });
            match ok {
                Some(true) => {
                    let mut tick = interval(Duration::from_millis(100));
                    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
                    Ok(Box::new(SimLink { world: self.world.clone(), addr: addr.to_string(), seq: 0, sent_status: false, tick }) as Box<dyn Link>)
                }
                Some(false) => Err("the Pawprint is not there, or another program holds it".into()),
                None => Err("no such Pawprint".into()),
            }
        })
    }
}

struct SimLink {
    world: SimControl,
    addr: String,
    seq: u8,
    sent_status: bool,
    tick: Interval,
}

impl Link for SimLink {
    fn next(&mut self) -> BoxFuture<'_, LinkEvent> {
        Box::pin(async move {
            if !self.sent_status {
                self.sent_status = true;
                let b = self.world.with(&self.addr, |d| d.battery).unwrap_or(0);
                return LinkEvent::Data(vec![0x51, 1, 3, b]);
            }
            loop {
                self.tick.tick().await;
                if !self.world.with(&self.addr, |d| d.stall && d.on && !d.drop_link).unwrap_or(false) {
                    break;
                }
            }
            let r = self.world.with(&self.addr, |d| {
                if !d.on || d.drop_link {
                    d.held = false;
                    d.drop_link = false;
                    return None;
                }
                Some([d.button as u8 * 7, d.acc, d.x as u8, d.y as u8, d.z as u8, d.volt])
            });
            match r.flatten() {
                None => LinkEvent::Down("link lost".into()),
                Some(v) => {
                    self.seq = self.seq.wrapping_add(1);
                    LinkEvent::Data(vec![0xd0, 1, self.seq, v[0], v[1], v[2], v[3], v[4], v[5]])
                }
            }
        })
    }

    fn write<'a>(&'a mut self, data: &'a [u8]) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.world.with(&self.addr, |d| d.written.push(data.to_vec()));
            // a `50` is answered with a status message, as the real one does
            Ok(())
        })
    }

    fn alive(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(async move { self.world.with(&self.addr, |d| d.on && d.held).unwrap_or(false) })
    }

    fn rssi(&mut self) -> BoxFuture<'_, Option<i16>> {
        Box::pin(async move { self.world.with(&self.addr, |d| d.rssi) })
    }

    fn close(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.world.with(&self.addr, |d| d.held = false);
        })
    }
}

/// What `--sim-pawprint` starts: two simulated Pawprints that shake and tilt a little by themselves, so the page has something to show.
pub fn demo_world() -> SimControl {
    let w = SimControl::new(&["18:24:13:02:60:87", "18:24:13:02:5F:C1"]);
    w.power("18:24:13:02:60:87", true);
    let wc = w.clone();
    tokio::spawn(async move {
        let mut t = 0u32;
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            t += 1;
            for addr in ["18:24:13:02:60:87", "18:24:13:02:5F:C1"] {
                wc.with(addr, |d| {
                    // a slow drift of the angles, a shake every ten seconds or so
                    d.x = (1.0 + 18.0 * ((t as f32) / 40.0).sin()) as i8;
                    d.z = (66.0 + 6.0 * ((t as f32) / 25.0).cos()) as i8;
                    d.acc = if t % 110 < 6 { 90 } else { t.is_multiple_of(3) as u8 };
                });
            }
        }
    });
    w
}
