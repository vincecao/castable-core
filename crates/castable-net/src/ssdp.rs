//! IPv4 SSDP: answers M-SEARCH and announces the device on each LAN interface.
//! A VPN or virtual adapter may be the default route, so one default multicast
//! membership is not enough. The messages come from `castable_core::device`.

use crate::{Discovery, DiscoveryStatus};
use castable_core::device::{announcements, parse_search, search_responses, Announce, DESCRIPTION_PATH};
use castable_core::DeviceInfo;
use if_addrs::{IfAddr, Ifv4Addr};
use socket2::{Domain, Protocol, SockRef, Socket, Type};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket as StdUdp};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::task::JoinSet;

pub const MULTICAST: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
pub const PORT: u16 = 1900;
const ANNOUNCE_EVERY: Duration = Duration::from_secs(15 * 60);
const RESCAN_EVERY: Duration = Duration::from_secs(30);
/// Searches answered at once (each waits up to 500 ms before replying). Past
/// this a flood of M-SEARCH packets is dropped instead of queueing tasks.
const MAX_PENDING_REPLIES: usize = 32;

/// Whether an M-SEARCH may be answered: it came from a private, shared
/// (CGNAT), link-local or loopback address. SSDP is LAN-only; answering a
/// public address would make the receiver a reflector for spoofed searches
/// (SSDP amplification) wherever port 1900 is reachable from the internet.
fn is_local_peer(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_private() || v4.is_link_local() || v4.is_loopback() || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments()[0];
            v6.is_loopback() || (seg & 0xfe00) == 0xfc00 || (seg & 0xffc0) == 0xfe80
        }
    }
}

type Networks = BTreeMap<String, Ipv4Addr>;

/// The local address the OS would use to reach `peer`. No packet is sent.
pub fn local_ip_for(peer: IpAddr) -> Option<IpAddr> {
    let s = StdUdp::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((peer, PORT)).ok()?;
    Some(s.local_addr().ok()?.ip()).filter(|ip| !ip.is_unspecified())
}

fn location(ip: IpAddr, http_port: u16) -> String {
    format!("http://{ip}:{http_port}{DESCRIPTION_PATH}")
}

#[derive(Clone, Copy)]
pub(crate) struct HttpEndpoint {
    pub port: u16,
    pub ipv4: Option<Ipv4Addr>,
}

fn serves(bound: Option<Ipv4Addr>, ip: Ipv4Addr) -> bool {
    bound.is_some_and(|b| b.is_unspecified() || b == ip)
}

fn lan_ipv4_interfaces() -> impl Iterator<Item = (String, Ifv4Addr)> {
    if_addrs::get_if_addrs().unwrap_or_default().into_iter().filter_map(|interface| {
        if !interface.is_oper_up() || interface.is_p2p() {
            return None;
        }
        match interface.addr {
            IfAddr::V4(addr) if !addr.ip.is_loopback() && !addr.ip.is_link_local() && !addr.ip.is_unspecified() => {
                Some((interface.name, addr))
            }
            _ => None,
        }
    })
}

/// A running LAN interface's first IPv4 address the HTTP listener serves.
fn lan_networks(bound: Option<Ipv4Addr>) -> Networks {
    let mut networks = Networks::new();
    for (name, addr) in lan_ipv4_interfaces().filter(|(_, addr)| serves(bound, addr.ip)) {
        networks.entry(name).or_insert(addr.ip);
    }
    networks
}

fn subnet(ip: Ipv4Addr, prefix: u8) -> Option<(Ipv4Addr, u8)> {
    // A default route or invalid prefix is not a LAN subnet.
    if !(1..=32).contains(&prefix) {
        return None;
    }
    Some(((u32::from(ip) & (u32::MAX << (32 - prefix))).into(), prefix))
}

/// The distinct IPv4 subnets of the interfaces eligible for SSDP.
pub fn lan_ipv4_subnets() -> Vec<(Ipv4Addr, u8)> {
    let mut subnets: Vec<_> = lan_ipv4_interfaces().filter_map(|(_, addr)| subnet(addr.ip, addr.prefixlen)).collect();
    subnets.sort_unstable();
    subnets.dedup();
    subnets
}

fn addresses(networks: &Networks) -> Vec<Ipv4Addr> {
    let mut addresses: Vec<_> = networks.values().copied().collect();
    addresses.sort_unstable();
    addresses.dedup();
    addresses
}

fn bind(port: u16) -> std::io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos"))))]
    s.set_reuse_port(true)?;
    s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
    s.set_multicast_loop_v4(true)?;
    // UPnP DA 2.0: multicast TTL defaults to 2, so discovery can cross one
    // router on a segmented trusted LAN without opening it to the internet.
    s.set_multicast_ttl_v4(2)?;
    s.set_nonblocking(true)?;
    UdpSocket::from_std(s.into())
}

/// Track memberships per interface, as the OS does. Retry failed joins on the
/// next scan. On explicit refresh also rejoin unchanged interfaces: a Wi-Fi
/// reconnect can drop the kernel membership without changing the address.
fn sync_groups(socket: &UdpSocket, joined: &mut Networks, now: &Networks, refresh: bool) -> bool {
    let sock = SockRef::from(socket);
    let mut changed = false;
    joined.retain(|name, ip| {
        if !refresh && now.get(name) == Some(ip) {
            return true;
        }
        let _ = sock.leave_multicast_v4(&MULTICAST, ip);
        tracing::debug!(%name, %ip, "ssdp: leaving membership");
        changed = true;
        false
    });
    for (name, &ip) in now {
        if joined.contains_key(name) {
            continue;
        }
        let join = || sock.join_multicast_v4(&MULTICAST, &ip);
        let result = join().or_else(|error| {
            // A membership on the old IP can survive an address change.
            sock.leave_multicast_v4(&MULTICAST, &ip).map_err(|_| error)?;
            join()
        });
        match result {
            Ok(()) => {
                tracing::info!(%name, %ip, "ssdp: listening on network");
                joined.insert(name.clone(), ip);
                changed = true;
            }
            Err(error) => tracing::debug!(%name, %ip, %error, "ssdp: can't join on network"),
        }
    }
    changed
}

/// A random-ish delay in `[0, max)`, so many devices don't answer at once.
fn jitter(max: Duration) -> Duration {
    let r = uuid::Uuid::new_v4().as_u128() as u64;
    Duration::from_millis(r % max.as_millis().max(1) as u64)
}

/// True when the OS accepted a complete set of announcements on a joined
/// interface. UDP acceptance does not prove delivery to anyone else.
async fn announce(
    socket: &UdpSocket,
    joined: &Networks,
    device: &DeviceInfo,
    kind: Announce,
    http_port: u16,
    port: u16,
) -> bool {
    if joined.is_empty() {
        return false;
    }
    let packets: Vec<_> =
        joined.values().map(|ip| (ip, announcements(device, kind, &location((*ip).into(), http_port)))).collect();
    let mut sent = false;
    for attempt in 0..2 {
        if attempt != 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        for (ip, messages) in &packets {
            if let Err(error) = SockRef::from(socket).set_multicast_if_v4(ip) {
                tracing::debug!(%ip, %error, "ssdp: can't select multicast interface");
                continue;
            }
            let mut complete = true;
            for msg in messages {
                if let Err(error) = socket.send_to(msg.as_bytes(), (MULTICAST, port)).await {
                    tracing::debug!(%ip, %error, "ssdp: can't send announcement");
                    complete = false;
                    break;
                }
            }
            sent |= complete;
        }
    }
    sent
}

const REBIND_BACKOFF: Duration = Duration::from_millis(200);

fn is_transient_recv_error(error: &std::io::Error) -> bool {
    // Winsock delivers WSAECONNRESET (ConnectionReset) on the next recv_from when a
    // prior UDP reply hit a closed ephemeral port; that is per-peer, not socket loss.
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
    )
}

pub async fn run(
    mut devices: watch::Receiver<DeviceInfo>,
    http: HttpEndpoint,
    port: Option<u16>,
    mut shutdown: watch::Receiver<bool>,
    mut refresh: watch::Receiver<()>,
    mut enabled: watch::Receiver<bool>,
    discovery: watch::Sender<Discovery>,
) {
    let http_port = http.port;
    // One-way startup gate: hold UDP bind and multicast announcements until
    // `Handle::enable_discovery` releases them.
    if port.is_some() && !*enabled.borrow_and_update() {
        Discovery::update(&discovery, DiscoveryStatus::Checking, Some(http_port), Vec::new());
        let woke = tokio::select! {
            biased;
            _ = shutdown.changed() => false,
            ready = enabled.wait_for(|&on| on) => ready.is_ok(),
        };
        if !woke || *shutdown.borrow() {
            return;
        }
    }
    // Sync watches after the gate so renames and refreshes that occurred while
    // paused are folded into the first announcement instead of replaying stale state.
    let mut device = devices.borrow_and_update().clone();
    refresh.borrow_and_update();
    let mut rescan = tokio::time::interval(RESCAN_EVERY);
    'socket: loop {
        let (mut socket, port) = loop {
            tokio::select! {
                _ = shutdown.changed() => return,
                _ = rescan.tick() => {},
                Ok(()) = refresh.changed() => {},
            }
            let status = if let Some(port) = port {
                match bind(port) {
                    Ok(socket) => break (Arc::new(socket), port),
                    Err(error) => {
                        if discovery.borrow().status != DiscoveryStatus::BindFailed {
                            tracing::warn!(%error, "ssdp: can't bind UDP {port}; will retry");
                        }
                        DiscoveryStatus::BindFailed
                    }
                }
            } else {
                DiscoveryStatus::Disabled
            };
            Discovery::update(&discovery, status, Some(http.port), addresses(&lan_networks(http.ipv4)));
        };

        let mut joined = Networks::new();
        // First tick announces immediately after the socket is bound.
        let mut ticker = tokio::time::interval(ANNOUNCE_EVERY);
        let mut buf = [0; 2048];
        let mut pending_replies = JoinSet::new();
        loop {
            let (announce_now, rejoin) = tokio::select! {
                r = socket.recv_from(&mut buf) => {
                    let (n, peer) = match r {
                        Ok(pair) => pair,
                        Err(error) if is_transient_recv_error(&error) => continue,
                        Err(error) => {
                            // iOS and similar mobile OSes can reclaim sockets across lock/background suspension.
                            tracing::warn!(%error, "ssdp: socket receive error; rebinding");
                            pending_replies.shutdown().await;
                            tokio::select! {
                                _ = shutdown.changed() => return,
                                _ = tokio::time::sleep(REBIND_BACKOFF) => {}
                            }
                            rescan.reset_immediately();
                            continue 'socket;
                        }
                    };
                    if !is_local_peer(peer.ip()) || pending_replies.len() >= MAX_PENDING_REPLIES { continue }
                    let Some(search) = parse_search(&String::from_utf8_lossy(&buf[..n])) else { continue };
                    let Some(ip) = local_ip_for(peer.ip()) else { continue };
                    if !matches!(ip, IpAddr::V4(ip) if serves(http.ipv4, ip)) { continue }
                    let replies = search_responses(&device, &search, &location(ip, http_port));
                    if replies.is_empty() { continue }
                    tracing::debug!(peer = %peer.ip(), st = %search.st, replies = replies.len(), "ssdp search");
                    let socket = socket.clone();
                    let delay = jitter(Duration::from_secs(u64::from(search.mx)).min(Duration::from_millis(500)));
                    pending_replies.spawn(async move {
                        tokio::time::sleep(delay).await;
                        for reply in replies {
                            let _ = socket.send_to(reply.as_bytes(), peer).await;
                        }
                    });
                    continue;
                }
                _ = pending_replies.join_next(), if !pending_replies.is_empty() => continue,
                _ = ticker.tick() => (true, false),
                _ = rescan.tick() => (false, false),
                Ok(()) = refresh.changed() => (true, true),
                Ok(()) = devices.changed() => {
                    let renamed = devices.borrow_and_update().clone();
                    tracing::info!(name = %renamed.friendly_name, config_id = renamed.config_id, "renamed; announcing again");
                    announce(&socket, &joined, &device, Announce::ByeBye, http_port, port).await;
                    device = renamed;
                    (true, false)
                }
                _ = shutdown.changed() => {
                    pending_replies.shutdown().await;
                    announce(&socket, &joined, &device, Announce::ByeBye, http_port, port).await;
                    tracing::info!("ssdp down");
                    return;
                }
            };
            let networks = lan_networks(http.ipv4);
            let changed = sync_groups(&socket, &mut joined, &networks, rejoin);
            let previous = discovery.borrow().status;
            let status = if networks.is_empty() {
                DiscoveryStatus::NoNetwork
            } else if announce_now || changed || previous != DiscoveryStatus::Listening {
                if announce(&socket, &joined, &device, Announce::Alive, http_port, port).await {
                    DiscoveryStatus::Listening
                } else if rejoin {
                    // Explicit foreground/network refresh failed on the existing socket;
                    // rebind once in case the OS reclaimed it while suspended.
                    match bind(port) {
                        Ok(fresh) => {
                            tracing::info!("ssdp: rebound socket on refresh");
                            socket = Arc::new(fresh);
                            joined.clear();
                            sync_groups(&socket, &mut joined, &networks, true);
                            if announce(&socket, &joined, &device, Announce::Alive, http_port, port).await {
                                DiscoveryStatus::Listening
                            } else {
                                DiscoveryStatus::MulticastUnavailable
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, "ssdp: couldn't rebind UDP {port} on refresh");
                            DiscoveryStatus::MulticastUnavailable
                        }
                    }
                } else {
                    DiscoveryStatus::MulticastUnavailable
                }
            } else {
                previous
            };
            Discovery::update(&discovery, status, Some(http_port), addresses(&networks));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first_network() -> Option<(String, Ipv4Addr)> {
        lan_networks(Some(Ipv4Addr::UNSPECIFIED)).into_iter().next()
    }

    #[test]
    fn transient_udp_recv_errors_do_not_trigger_ssdp_rebind() {
        for kind in [
            std::io::ErrorKind::WouldBlock,
            std::io::ErrorKind::Interrupted,
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::ConnectionRefused,
            std::io::ErrorKind::ConnectionAborted,
        ] {
            assert!(is_transient_recv_error(&std::io::Error::new(kind, "transient")), "{kind:?}");
        }
        for kind in [std::io::ErrorKind::BrokenPipe, std::io::ErrorKind::InvalidInput, std::io::ErrorKind::Other] {
            assert!(!is_transient_recv_error(&std::io::Error::new(kind, "fatal")), "{kind:?}");
        }
    }

    #[tokio::test]
    async fn multicast_messages_use_the_upnp_default_ttl() {
        let socket = bind(0).unwrap();
        assert_eq!(SockRef::from(&socket).multicast_ttl_v4().unwrap(), 2);
    }

    #[test]
    fn lan_subnets_are_network_addresses_and_never_the_default_route() {
        assert_eq!(subnet(Ipv4Addr::new(192, 0, 2, 201), 25), Some((Ipv4Addr::new(192, 0, 2, 128), 25)));
        assert_eq!(subnet(Ipv4Addr::new(198, 51, 100, 9), 32), Some((Ipv4Addr::new(198, 51, 100, 9), 32)));
        assert_eq!(subnet(Ipv4Addr::new(203, 0, 113, 8), 0), None);
    }

    #[tokio::test]
    async fn a_changed_or_reconnected_network_has_a_membership() {
        let Some((name, ip)) = first_network() else { return };
        let socket = bind(0).unwrap();
        let mut joined = Networks::new();
        let now = [(name.clone(), ip)].into();
        assert!(sync_groups(&socket, &mut joined, &now, false));
        joined.insert(name.clone(), Ipv4Addr::new(192, 0, 2, 99));
        assert!(sync_groups(&socket, &mut joined, &now, false));
        assert_eq!(joined, now);
        assert!(!sync_groups(&socket, &mut joined, &now, false));
        assert!(sync_groups(&socket, &mut joined, &now, true));
        assert_eq!(joined, now);
        assert!(sync_groups(&socket, &mut joined, &Networks::new(), false));
        assert!(joined.is_empty());
    }

    #[tokio::test]
    async fn a_failed_rejoin_does_not_keep_a_stale_membership() {
        let socket = bind(0).unwrap();
        let name = "test0".to_string();
        let mut joined = [(name.clone(), Ipv4Addr::new(192, 0, 2, 1))].into();
        let now = [(name, Ipv4Addr::new(192, 0, 2, 2))].into();
        sync_groups(&socket, &mut joined, &now, false);
        assert!(joined.is_empty());
        sync_groups(&socket, &mut joined, &now, false);
        assert!(joined.is_empty());
    }

    #[test]
    fn only_local_addresses_are_answered() {
        for local in [
            "192.168.1.20",
            "10.0.0.5",
            "172.16.3.4",
            "100.64.0.9",
            "169.254.1.1",
            "127.0.0.1",
            "fe80::1",
            "fd00::1",
            "::ffff:192.168.1.20",
        ] {
            assert!(is_local_peer(local.parse().unwrap()), "{local}");
        }
        for public in ["192.0.2.10", "203.0.113.8", "100.128.0.1", "2001:db8::1", "::ffff:203.0.113.8"] {
            assert!(!is_local_peer(public.parse().unwrap()), "{public}");
        }
    }
}
