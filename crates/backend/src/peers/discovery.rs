//! mDNS/DNS-SD: advertises this machine as `_superviser._tcp` and browses for others.
//!
//! The advertisement carries only an id (derived from the certificate), a display name, the app
//! version and whether a pairing code is open. What a machine has (models, memory, projects) is
//! only told to machines it paired with, over the authenticated peer API.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::Context;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

use super::{DiscoveredPeer, SERVICE_TYPE};
use crate::events::AppEvent;
use crate::state::App;

pub struct Advertiser {
    daemon: ServiceDaemon,
    state: Mutex<AdState>,
}

struct AdState {
    id: String,
    name: String,
    port: u16,
    pairable: bool,
}

fn service_info(st: &AdState) -> anyhow::Result<ServiceInfo> {
    let props = [
        ("id", st.id.as_str()),
        ("n", st.name.as_str()),
        ("v", env!("CARGO_PKG_VERSION")),
        ("pair", if st.pairable { "1" } else { "0" }),
    ];
    let host = format!("superviser-{}.local.", st.id);
    Ok(ServiceInfo::new(SERVICE_TYPE, &st.id, &host, "", st.port, &props[..])?.enable_addr_auto())
}

impl Advertiser {
    pub fn start(id: &str, name: &str, port: u16, pairable: bool) -> anyhow::Result<Self> {
        let daemon = ServiceDaemon::new().context("starting mDNS")?;
        let state = AdState { id: id.to_string(), name: name.chars().take(63).collect(), port, pairable };
        daemon.register(service_info(&state)?).context("advertising over mDNS")?;
        Ok(Self { daemon, state: Mutex::new(state) })
    }

    fn reregister(&self) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match service_info(&st) {
            Ok(info) => {
                if let Err(e) = self.daemon.register(info) {
                    tracing::warn!("machines: updating mDNS advertisement: {e}");
                }
            }
            Err(e) => tracing::warn!("machines: updating mDNS advertisement: {e:#}"),
        }
    }

    pub fn set_pairable(&self, pairable: bool) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.pairable == pairable {
                return;
            }
            st.pairable = pairable;
        }
        self.reregister();
    }

    pub fn set_name(&self, name: &str) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.name = name.chars().take(63).collect();
        }
        self.reregister();
    }

    pub fn stop(self) {
        let _ = self.daemon.shutdown();
    }
}

/// Orders addresses so the most likely reachable come first: private IPv4, other IPv4
/// (e.g. Tailscale's 100.64/10), then IPv6 other than link-local (which needs a zone id).
fn rank(addr: &IpAddr) -> u8 {
    match addr {
        IpAddr::V4(v4) if v4.is_private() => 0,
        IpAddr::V4(v4) if v4.is_link_local() => 3,
        IpAddr::V4(_) => 1,
        IpAddr::V6(v6) if (v6.segments()[0] & 0xffc0) == 0xfe80 => 4,
        IpAddr::V6(_) => 2,
    }
}

pub(crate) fn order_addresses(mut addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    addrs.sort_by_key(|a| (rank(&a.ip()), a.to_string()));
    addrs.retain(|a| !a.ip().is_loopback() && !a.ip().is_unspecified());
    // A link-local address is only kept when nothing better exists.
    if addrs.iter().any(|a| rank(&a.ip()) < 3) {
        addrs.retain(|a| rank(&a.ip()) < 3);
    }
    addrs
}

pub fn browse(adv: &Advertiser, app: Arc<App>, own_id: String) -> tokio::task::JoinHandle<()> {
    let receiver = adv.daemon.browse(SERVICE_TYPE);
    tokio::spawn(async move {
        let receiver = match receiver {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("machines: mDNS browse failed: {e}");
                return;
            }
        };
        while let Ok(event) = receiver.recv_async().await {
            match event {
                ServiceEvent::ServiceResolved(svc) => {
                    let Some(id) = svc.get_property_val_str("id").map(str::to_string) else { continue };
                    if id == own_id || id.len() != 16 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
                        continue;
                    }
                    let addrs: Vec<SocketAddr> =
                        svc.get_addresses().iter().map(|ip| SocketAddr::new(ip.to_ip_addr(), svc.port)).collect();
                    let peer = DiscoveredPeer {
                        id: id.clone(),
                        name: svc.get_property_val_str("n").unwrap_or("Machine").chars().take(63).collect(),
                        version: svc.get_property_val_str("v").unwrap_or("").chars().take(32).collect(),
                        addresses: order_addresses(addrs),
                        pairable: svc.get_property_val_str("pair") == Some("1"),
                        seen: Instant::now(),
                    };
                    let known = app.peers.paired_peer(&id).is_some();
                    app.peers.set_discovered(peer);
                    if known {
                        app.peers.check(&id).await;
                        app.peers_changed().await;
                    } else {
                        app.bus.emit(AppEvent::Peers);
                    }
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    let instance = fullname.split('.').next().unwrap_or("").to_string();
                    app.peers.remove_discovered(&instance);
                    app.bus.emit(AppEvent::Peers);
                }
                _ => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_private_ipv4_and_drops_link_local_when_possible() {
        let addrs: Vec<SocketAddr> = ["[fe80::1]:1", "169.254.3.4:1", "100.101.102.103:1", "192.168.1.5:1", "127.0.0.1:1", "[2001:db8::5]:1"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        let ordered: Vec<String> = order_addresses(addrs).iter().map(|a| a.to_string()).collect();
        assert_eq!(ordered, ["192.168.1.5:1", "100.101.102.103:1", "[2001:db8::5]:1"]);
        let only_ll: Vec<SocketAddr> = vec!["169.254.3.4:1".parse().unwrap()];
        assert_eq!(order_addresses(only_ll).len(), 1);
    }
}
