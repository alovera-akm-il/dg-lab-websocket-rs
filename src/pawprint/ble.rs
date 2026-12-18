//! The real Bluetooth link, over BlueZ (`btleplug`). Only Pawprints are ever listed or connected, by name or by the service they
//! advertise, and a Coyote is never touched. The firmware-update service on a Pawprint is never written to.

use std::{collections::HashMap, pin::Pin, time::Duration};

use btleplug::{
    api::{Central, CentralEvent, CharPropFlags, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType, bleuuid::uuid_from_u16},
    platform::{Adapter, Manager, Peripheral, PeripheralId},
};
use futures_util::{Stream, StreamExt, future::BoxFuture};
use tracing::debug;
use tokio::sync::OnceCell;
use uuid::Uuid;

use super::{
    backend::{Backend, Found, Link, LinkEvent},
    proto,
};

pub struct BleBackend {
    adapter: OnceCell<Adapter>,
}

impl BleBackend {
    pub fn new() -> Self {
        BleBackend { adapter: OnceCell::new() }
    }

    async fn adapter(&self) -> Result<&Adapter, String> {
        self.adapter
            .get_or_try_init(|| async {
                let m = Manager::new().await.map_err(|e| format!("Bluetooth is not available: {e}"))?;
                let adapters = m.adapters().await.map_err(|e| format!("cannot list the Bluetooth adapters: {e}"))?;
                adapters.into_iter().next().ok_or_else(|| "no Bluetooth adapter found (is Bluetooth on, and is the bluetooth service running?)".to_string())
            })
            .await
    }
}

impl Default for BleBackend {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether what a device advertises says it is a Pawprint: its name, or the service the Pawprint advertises.
fn is_pawprint(name: Option<&str>, services: &[Uuid]) -> bool {
    name.is_some_and(|n| proto::NAMES.contains(&n)) || services.contains(&uuid_from_u16(proto::SERVICE))
}

impl Backend for BleBackend {
    fn name(&self) -> &'static str {
        "bluetooth"
    }

    fn scan(&self, secs: f32) -> BoxFuture<'_, Result<Vec<Found>, String>> {
        Box::pin(async move {
            let adapter = self.adapter().await?;
            // BlueZ remembers every device it has ever heard, so what is in the list says nothing about what is switched on now. A device
            // is heard now if it sends a signal-strength update while this scan runs.
            let mut events = adapter.events().await.map_err(|e| format!("cannot listen for devices: {e}"))?;
            adapter.start_scan(ScanFilter::default()).await.map_err(|e| format!("cannot start looking: {e}"))?;
            let mut heard: HashMap<PeripheralId, i16> = HashMap::new();
            let end = tokio::time::Instant::now() + Duration::from_secs_f32(secs);
            while let Ok(Some(ev)) = tokio::time::timeout_at(end, events.next()).await {
                if let CentralEvent::RssiUpdate { id, rssi } = ev {
                    heard.insert(id, rssi);
                }
            }
            let peripherals = adapter.peripherals().await.map_err(|e| format!("cannot list what was heard: {e}"))?;
            let _ = adapter.stop_scan().await;
            let mut out = Vec::new();
            for p in peripherals {
                let Ok(Some(props)) = p.properties().await else { continue };
                let name = props.local_name.as_deref().or(props.advertisement_name.as_deref());
                let yes = is_pawprint(name, &props.services);
                let rssi = heard.get(&p.id()).copied();
                if yes {
                    debug!("{} is a Pawprint (name {:?}), {}", p.address(), name, rssi.map_or("remembered, not heard now".to_string(), |r| format!("heard now at {r} dBm")));
                    out.push(Found { addr: p.address().to_string().to_uppercase(), rssi });
                }
            }
            Ok(out)
        })
    }

    fn connect<'a>(&'a self, addr: &'a str) -> BoxFuture<'a, Result<Box<dyn Link>, String>> {
        Box::pin(async move {
            let adapter = self.adapter().await?;
            let peripherals = adapter.peripherals().await.map_err(|e| format!("cannot list what was heard: {e}"))?;
            let p = peripherals.into_iter().find(|p| p.address().to_string().eq_ignore_ascii_case(addr)).ok_or_else(|| "it has not been heard yet".to_string())?;
            // a Coyote is never connected, even if its address was somehow saved
            if let Ok(Some(props)) = p.properties().await {
                let name = props.local_name.as_deref().or(props.advertisement_name.as_deref());
                if !is_pawprint(name, &props.services) {
                    return Err("that is not a Pawprint".into());
                }
            }
            p.connect().await.map_err(|e| format!("could not connect: {e}"))?;
            if let Err(e) = p.discover_services().await {
                let _ = p.disconnect().await;
                return Err(format!("could not read its services: {e}"));
            }
            let (service, write_uuid, notify_uuid) = (uuid_from_u16(proto::SERVICE), uuid_from_u16(proto::WRITE), uuid_from_u16(proto::NOTIFY));
            let chars = p.characteristics();
            let find = |u: Uuid, flag: CharPropFlags| chars.iter().find(|c| c.uuid == u && c.service_uuid == service && c.properties.intersects(flag)).cloned();
            let (Some(write), Some(notify)) = (find(write_uuid, CharPropFlags::WRITE_WITHOUT_RESPONSE | CharPropFlags::WRITE), find(notify_uuid, CharPropFlags::NOTIFY)) else {
                let _ = p.disconnect().await;
                return Err("it does not have the Pawprint's characteristics".into());
            };
            // turning notifications on can fail the first time or two; try again before giving up
            let mut last_err = String::new();
            let mut ok = false;
            for _ in 0..4 {
                match p.subscribe(&notify).await {
                    Ok(()) => {
                        ok = true;
                        break;
                    }
                    Err(e) => {
                        last_err = e.to_string();
                        tokio::time::sleep(Duration::from_millis(300)).await;
                    }
                }
            }
            if !ok {
                let _ = p.disconnect().await;
                return Err(format!("could not turn its notifications on: {last_err}"));
            }
            let stream = p.notifications().await.map_err(|e| format!("could not listen to it: {e}"))?;
            Ok(Box::new(BleLink { p, write, notify_uuid, stream }) as Box<dyn Link>)
        })
    }
}

struct BleLink {
    p: Peripheral,
    write: Characteristic,
    notify_uuid: Uuid,
    stream: Pin<Box<dyn Stream<Item = btleplug::api::ValueNotification> + Send>>,
}

impl Link for BleLink {
    fn next(&mut self) -> BoxFuture<'_, LinkEvent> {
        Box::pin(async move {
            loop {
                match self.stream.next().await {
                    Some(n) if n.uuid == self.notify_uuid => return LinkEvent::Data(n.value),
                    Some(_) => continue,
                    None => return LinkEvent::Down("the Bluetooth link ended".into()),
                }
            }
        })
    }

    fn write<'a>(&'a mut self, data: &'a [u8]) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move { self.p.write(&self.write, data, WriteType::WithoutResponse).await.map_err(|e| e.to_string()) })
    }

    fn alive(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(async move { self.p.is_connected().await.unwrap_or(false) })
    }

    fn rssi(&mut self) -> BoxFuture<'_, Option<i16>> {
        Box::pin(async move { self.p.properties().await.ok().flatten().and_then(|p| p.rssi) })
    }

    fn close(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.p.disconnect().await;
        })
    }
}
