//! SSDP: answers M-SEARCH on 239.255.255.250:1900 and announces the device
//! (alive on start and every 15 minutes, byebye on shutdown, and byebye then
//! alive on a rename, so senders drop the old name). The messages
//! themselves come from `castable_core::device`.
//!
//! It listens and announces on every IPv4 network of this computer, not only
//! the OS's default one: on a computer with a VPN or virtual adapters
//! (Hyper-V, WSL, Docker, VirtualBox) the default can be one no phone is on,
//! and Windows joins the multicast group only there when asked for "any".

use castable_core::device::{announcements, parse_search, search_responses, Announce, DESCRIPTION_PATH};
use castable_core::DeviceInfo;
use socket2::{Domain, Protocol, SockRef, Socket, Type};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket as StdUdp};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::watch;

pub const MULTICAST: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
pub const PORT: u16 = 1900;
const ANNOUNCE_EVERY: Duration = Duration::from_secs(15 * 60);
/// How often to look for networks that came or went (Wi-Fi reconnects, a VPN).
const RESCAN_EVERY: Duration = Duration::from_secs(30);

/// The local address the OS would use to reach `peer`. Picks the right
/// interface on machines with several networks. No packet is sent.
pub fn local_ip_for(peer: IpAddr) -> Option<IpAddr> {
    let s = StdUdp::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((peer, PORT)).ok()?;
    Some(s.local_addr().ok()?.ip()).filter(|ip| !ip.is_unspecified())
}

pub fn location(ip: IpAddr, http_port: u16) -> String {
    format!("http://{ip}:{http_port}{DESCRIPTION_PATH}")
}

/// This computer's networks a phone could be on: each interface's first
/// IPv4 address that isn't loopback or link-local (169.254.x.x, a network
/// without DHCP), keyed by interface name. One per interface, because the OS
/// keeps group memberships per interface.
pub fn lan_networks() -> BTreeMap<String, Ipv4Addr> {
    let Ok(ifs) = if_addrs::get_if_addrs() else { return BTreeMap::new() };
    let mut out = BTreeMap::new();
    for i in ifs {
        if let IpAddr::V4(ip) = i.ip() {
            if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() {
                out.entry(i.name).or_insert(ip);
            }
        }
    }
    out
}

fn bind(port: u16) -> std::io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos"))))]
    s.set_reuse_port(true)?;
    s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
    s.set_multicast_loop_v4(true)?;
    s.set_nonblocking(true)?;
    UdpSocket::from_std(s.into())
}

/// The networks the socket listens on, kept in step with the computer's:
/// interface name → the address it is joined (and announced) on.
struct Groups {
    joined: BTreeMap<String, Ipv4Addr>,
    /// Joined on the OS's default interface only: no network could be listed.
    fallback: bool,
}

impl Groups {
    fn new() -> Self {
        Self { joined: BTreeMap::new(), fallback: false }
    }

    /// Joins the group on networks that appeared and leaves ones that went.
    /// True when something changed.
    fn sync(&mut self, socket: &UdpSocket) -> bool {
        self.sync_to(socket, lan_networks())
    }

    /// [`Groups::sync`] against a given network list.
    ///
    /// Tracked per interface, as the OS keeps memberships. A repeated join is
    /// recognised by its `AddrInUse` error (the membership outlived the old
    /// address); any other failure is retried on the next scan:
    /// - a new interface is joined; if that fails it is tried again next scan;
    /// - an interface whose address changed (a new DHCP lease) leaves by the
    ///   old address and joins by the new one. If the rejoin fails with
    ///   anything but a duplicate membership, the interface is dropped, so
    ///   the next scan retries the join instead of assuming it is joined;
    /// - the startup "any" join is left before joining real interfaces, so it
    ///   never makes the default interface's join a duplicate.
    fn sync_to(&mut self, socket: &UdpSocket, now: BTreeMap<String, Ipv4Addr>) -> bool {
        let sock = SockRef::from(socket);
        let mut changed = false;
        if self.fallback && !now.is_empty() {
            let _ = sock.leave_multicast_v4(&MULTICAST, &Ipv4Addr::UNSPECIFIED);
            self.fallback = false;
        }
        let gone: Vec<String> = self.joined.keys().filter(|name| !now.contains_key(*name)).cloned().collect();
        for name in gone {
            if let Some(ip) = self.joined.remove(&name) {
                let _ = sock.leave_multicast_v4(&MULTICAST, &ip);
                tracing::info!(%name, %ip, "ssdp: network gone");
                changed = true;
            }
        }
        for (name, ip) in now {
            match self.joined.get(&name).copied() {
                Some(old) if old == ip => {}
                Some(old) => {
                    let _ = sock.leave_multicast_v4(&MULTICAST, &old);
                    let joined = match sock.join_multicast_v4(&MULTICAST, &ip) {
                        Ok(()) => true,
                        // The membership outlived the old address, so the
                        // join is a duplicate: it is in the group either way.
                        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                            tracing::debug!(%name, %ip, error = %e, "ssdp: rejoin after an address change (still a member)");
                            true
                        }
                        Err(e) => {
                            tracing::debug!(%name, %ip, error = %e, "ssdp: can't rejoin after an address change; will retry");
                            false
                        }
                    };
                    if joined {
                        tracing::info!(%name, from = %old, to = %ip, "ssdp: network address changed");
                        self.joined.insert(name, ip);
                    } else {
                        // Left absent, so the next rescan retries the join
                        // instead of seeing old == ip and doing nothing.
                        self.joined.remove(&name);
                    }
                    changed = true;
                }
                None => match sock.join_multicast_v4(&MULTICAST, &ip) {
                    Ok(()) => {
                        tracing::info!(%name, %ip, "ssdp: listening on network");
                        self.joined.insert(name, ip);
                        changed = true;
                    }
                    Err(e) => tracing::debug!(%name, %ip, error = %e, "ssdp: can't join on network"),
                },
            }
        }
        if self.joined.is_empty() && !self.fallback {
            self.fallback = sock.join_multicast_v4(&MULTICAST, &Ipv4Addr::UNSPECIFIED).is_ok();
            changed |= self.fallback;
        }
        changed
    }
}

/// A random-ish delay in `[0, max)`, so many devices don't answer at once.
fn jitter(max: Duration) -> Duration {
    let r = uuid::Uuid::new_v4().as_u128() as u64;
    Duration::from_millis(r % max.as_millis().max(1) as u64)
}

/// Sends one kind of announcement for `device` on each network, with that
/// network's address in LOCATION, twice: UDP is lossy.
async fn announce(socket: &UdpSocket, groups: &Groups, device: &DeviceInfo, kind: Announce, http_port: u16, port: u16) {
    let targets: Vec<(Option<Ipv4Addr>, String)> = if groups.joined.is_empty() {
        vec![(None, default_location(http_port))]
    } else {
        groups.joined.values().map(|ip| (Some(*ip), location((*ip).into(), http_port))).collect()
    };
    for _ in 0..2 {
        for (ip, location) in &targets {
            if let Some(ip) = ip {
                if SockRef::from(socket).set_multicast_if_v4(ip).is_err() {
                    continue;
                }
            }
            for msg in announcements(device, kind, location) {
                let _ = socket.send_to(msg.as_bytes(), (MULTICAST, port)).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn default_location(http_port: u16) -> String {
    location(local_ip_for(MULTICAST.into()).unwrap_or(Ipv4Addr::LOCALHOST.into()), http_port)
}

pub async fn run(
    mut devices: watch::Receiver<DeviceInfo>,
    http_port: u16,
    port: u16,
    mut shutdown: watch::Receiver<bool>,
) {
    let socket = match bind(port) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            tracing::warn!(error = %e, "SSDP disabled: can't bind UDP {port}; senders must use the IP directly");
            return;
        }
    };
    let mut groups = Groups::new();
    groups.sync(&socket);
    let mut device = devices.borrow_and_update().clone();
    tracing::info!(location = %default_location(http_port), port, networks = groups.joined.len(), "ssdp up");
    announce(&socket, &groups, &device, Announce::Alive, http_port, port).await;
    let mut ticker = tokio::time::interval(ANNOUNCE_EVERY);
    ticker.tick().await;
    let mut rescan = tokio::time::interval(RESCAN_EVERY);
    rescan.tick().await;
    let mut buf = vec![0u8; 2048];
    loop {
        tokio::select! {
            r = socket.recv_from(&mut buf) => {
                let Ok((n, peer)) = r else { continue };
                let Some(search) = parse_search(&String::from_utf8_lossy(&buf[..n])) else { continue };
                let ip = local_ip_for(peer.ip()).unwrap_or(Ipv4Addr::LOCALHOST.into());
                let replies = search_responses(&device, &search, &location(ip, http_port));
                if replies.is_empty() { continue }
                tracing::debug!(peer = %peer.ip(), st = %search.st, replies = replies.len(), "ssdp search");
                let socket = socket.clone();
                let delay = jitter(Duration::from_secs(u64::from(search.mx)).min(Duration::from_millis(500)));
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    for r in replies {
                        let _ = socket.send_to(r.as_bytes(), peer).await;
                    }
                });
            }
            _ = ticker.tick() => announce(&socket, &groups, &device, Announce::Alive, http_port, port).await,
            _ = rescan.tick() => {
                if groups.sync(&socket) {
                    announce(&socket, &groups, &device, Announce::Alive, http_port, port).await;
                }
            }
            Ok(()) = devices.changed() => {
                let renamed = devices.borrow_and_update().clone();
                tracing::info!(name = %renamed.friendly_name, config_id = renamed.config_id, "renamed; announcing again");
                announce(&socket, &groups, &device, Announce::ByeBye, http_port, port).await;
                device = renamed;
                announce(&socket, &groups, &device, Announce::Alive, http_port, port).await;
            }
            _ = shutdown.changed() => {
                announce(&socket, &groups, &device, Announce::ByeBye, http_port, port).await;
                tracing::info!("ssdp down");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first_network() -> Option<(String, Ipv4Addr)> {
        lan_networks().into_iter().next()
    }

    /// A network whose address changed keeps announcing with the new one when
    /// the rejoin succeeds or the membership is already there (a duplicate
    /// join); a real rejoin failure drops it instead (see the test below).
    #[tokio::test]
    async fn an_address_change_keeps_the_network() {
        let Some((name, ip)) = first_network() else { return }; // no network here
        let socket = bind(0).unwrap();
        let mut groups = Groups::new();
        assert!(groups.sync_to(&socket, [(name.clone(), ip)].into()));
        // As if the interface had another address before (its lease changed to `ip`).
        groups.joined.insert(name.clone(), Ipv4Addr::new(192, 0, 2, 99));
        assert!(groups.sync_to(&socket, [(name.clone(), ip)].into()));
        assert_eq!(groups.joined.get(&name), Some(&ip));
        assert!(!groups.sync_to(&socket, [(name.clone(), ip)].into()), "nothing changed the second time");
        assert!(groups.sync_to(&socket, BTreeMap::new()), "the network went");
        assert!(groups.joined.is_empty());
    }

    /// A rejoin that really fails drops the network, so the next rescan
    /// retries the join instead of assuming it is still joined. Needs no
    /// real network: 192.0.2.0/24 is TEST-NET-1, never assigned to an
    /// interface, so the join fails with a real error, not a duplicate.
    #[tokio::test]
    async fn a_failed_rejoin_is_retried_on_the_next_scan() {
        let socket = bind(0).unwrap();
        let mut groups = Groups::new();
        let name = "test0".to_string();
        // As if the interface was joined on an old address (its lease changed).
        groups.joined.insert(name.clone(), Ipv4Addr::new(192, 0, 2, 99));
        let now: BTreeMap<String, Ipv4Addr> = [(name.clone(), Ipv4Addr::new(192, 0, 2, 1))].into();
        groups.sync_to(&socket, now.clone());
        assert!(
            !groups.joined.contains_key(&name),
            "a failed rejoin must leave the network unjoined, so the next scan retries"
        );
        groups.sync_to(&socket, now);
        assert!(!groups.joined.contains_key(&name), "the retry must not record the network as joined either");
    }

    /// The startup "any" join is left first, so the real interface's join isn't a duplicate.
    #[tokio::test]
    async fn the_fallback_gives_way_to_real_networks() {
        let Some((name, ip)) = first_network() else { return };
        let socket = bind(0).unwrap();
        let mut groups = Groups::new();
        assert!(groups.sync_to(&socket, BTreeMap::new()));
        assert!(groups.fallback);
        assert!(groups.sync_to(&socket, [(name.clone(), ip)].into()));
        assert!(!groups.fallback);
        assert_eq!(groups.joined.get(&name), Some(&ip));
    }
}
