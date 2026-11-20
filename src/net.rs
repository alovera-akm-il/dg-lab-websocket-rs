//! Finding the Wi-Fi interface, so the pairing address uses the address the phone can reach.

use std::{net::Ipv4Addr, path::Path};

#[derive(Clone, Debug)]
pub struct WifiInfo {
    pub iface: String,
    pub ip: Ipv4Addr,
}

/// The first IPv4 address on a wireless interface: one with a `wireless` or `phy80211` entry in sysfs, or, failing
/// that, a name starting with `wl`. Loopback and VPN interfaces (such as Tailscale) are never chosen.
pub fn detect_wifi() -> Option<WifiInfo> {
    let ifaces = if_addrs::get_if_addrs().ok()?;
    let is_wireless = |name: &str| {
        let base = Path::new("/sys/class/net").join(name);
        base.join("wireless").exists() || base.join("phy80211").exists()
    };
    let v4 = |i: &if_addrs::Interface| match i.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() => Some(ip),
        _ => None,
    };
    let find = |pred: &dyn Fn(&str) -> bool| {
        ifaces.iter().filter(|i| pred(&i.name)).find_map(|i| v4(i).map(|ip| WifiInfo { iface: i.name.clone(), ip }))
    };
    find(&is_wireless).or_else(|| find(&|n: &str| n.starts_with("wl")))
}
