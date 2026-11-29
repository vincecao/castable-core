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
use std::collections::BTreeSet;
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

/// This computer's IPv4 addresses a phone could be on: not loopback, not
/// link-local (169.254.x.x, a network without DHCP).
pub fn lan_ipv4s() -> BTreeSet<Ipv4Addr> {
    let Ok(ifs) = if_addrs::get_if_addrs() else { return BTreeSet::new() };
    ifs.into_iter()
        .filter_map(|i| match i.ip() {
            IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() => Some(ip),
            _ => None,
        })
        .collect()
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

/// The networks the socket listens on, kept in step with the computer's.
struct Groups {
    joined: BTreeSet<Ipv4Addr>,
    /// Joined on the OS's default interface only: no address could be listed.
    fallback: bool,
}

impl Groups {
    fn new() -> Self {
        Self { joined: BTreeSet::new(), fallback: false }
    }

    /// Joins the group on networks that appeared and leaves ones that went.
    /// True when something changed.
    fn sync(&mut self, socket: &UdpSocket) -> bool {
        self.sync_to(socket, lan_ipv4s())
    }

    /// [`Groups::sync`] against a given address list.
    ///
    /// The OS keeps memberships per interface, but this tracks addresses. When
    /// a network's address changes (a new DHCP lease), leaving by the old
    /// address fails (it's gone) and joining by the new one says "already a
    /// member": that interface is in the group, so it counts as joined, and
    /// so does an interface the startup "any" join already covered.
    fn sync_to(&mut self, socket: &UdpSocket, now: BTreeSet<Ipv4Addr>) -> bool {
        let sock = SockRef::from(socket);
        let mut changed = false;
        for gone in self.joined.difference(&now).copied().collect::<Vec<_>>() {
            let _ = sock.leave_multicast_v4(&MULTICAST, &gone);
            self.joined.remove(&gone);
            tracing::info!(ip = %gone, "ssdp: network gone");
            changed = true;
        }
        for ip in now.difference(&self.joined).copied().collect::<Vec<_>>() {
            let joined = match sock.join_multicast_v4(&MULTICAST, &ip) {
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => Ok(()),
                other => other,
            };
            match joined {
                Ok(()) => {
                    self.joined.insert(ip);
                    tracing::info!(%ip, "ssdp: listening on network");
                    changed = true;
                }
                Err(e) => tracing::debug!(%ip, error = %e, "ssdp: can't join on network"),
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
        groups.joined.iter().map(|ip| (Some(*ip), location((*ip).into(), http_port))).collect()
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

    /// A network whose address changed, or one the "any" join already covered,
    /// is still in the group: it must count as joined, not be retried forever.
    #[tokio::test]
    async fn an_interface_already_in_the_group_counts_as_joined() {
        let Some(ip) = lan_ipv4s().into_iter().next() else { return }; // no network here
        let socket = bind(0).unwrap();
        assert!(Groups::new().sync_to(&socket, [ip].into()));
        // State that lost track of it (the address came back after a lease change).
        let mut groups = Groups::new();
        assert!(groups.sync_to(&socket, [ip].into()));
        assert!(groups.joined.contains(&ip));
        assert!(!groups.sync_to(&socket, [ip].into()), "nothing changed the second time");
    }
}
