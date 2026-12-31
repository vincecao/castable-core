use crate::{http, ssdp, Discovery, DiscoveryStatus};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use socket2::{Domain, Protocol, SockRef, Socket, Type};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroU16;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

pub(crate) struct Restart {
    pub port: Option<NonZeroU16>,
    pub reply: oneshot::Sender<io::Result<SocketAddr>>,
}

/// Owns the network tasks across rebinds, separately from the playback actor.
pub(crate) struct Network {
    pub ctx: Arc<http::Ctx>,
    pub ssdp_port: Option<u16>,
    pub discovery: watch::Sender<Discovery>,
    pub refresh: watch::Receiver<()>,
    pub discovery_enabled: watch::Receiver<bool>,
    pub shutdown: watch::Receiver<bool>,
    pub restart: mpsc::Receiver<Restart>,
}

pub(crate) struct BoundHttp {
    listener: TcpListener,
    pub addr: SocketAddr,
    ipv4: Option<Ipv4Addr>,
}

impl BoundHttp {
    fn is_healthy(&self) -> bool {
        self.listener.local_addr().is_ok() && matches!(SockRef::from(&self.listener).take_error(), Ok(None))
    }
}

pub(crate) fn bind_http(mut addr: SocketAddr, fallback: bool) -> io::Result<BoundHttp> {
    // TCP is not shared. On BSD, SO_REUSEADDR can allow a wildcard socket
    // to overlap an existing specific-address listener.
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    socket.set_reuse_address(true)?;
    #[cfg(windows)]
    exclusive_address(&socket)?;
    if let Err(error) = socket.bind(&addr.into()) {
        let occupied = error.kind() == io::ErrorKind::AddrInUse;
        // Winsock can report an exclusive reservation as WSAEACCES.
        #[cfg(windows)]
        let occupied = occupied || error.raw_os_error() == Some(windows_sys::Win32::Networking::WinSock::WSAEACCES);
        if !fallback || addr.port() == 0 || !occupied {
            return Err(error);
        }
        tracing::warn!(port = addr.port(), "HTTP port unavailable; using a free one");
        addr.set_port(0);
        socket.bind(&addr.into())?;
    }
    socket.listen(128)?;
    socket.set_nonblocking(true)?;
    let ipv4 = match addr {
        SocketAddr::V4(v4) => Some(*v4.ip()),
        SocketAddr::V6(v6) if !socket.only_v6()? => {
            if v6.ip().is_unspecified() {
                Some(Ipv4Addr::UNSPECIFIED)
            } else {
                v6.ip().to_ipv4_mapped()
            }
        }
        SocketAddr::V6(_) => None,
    };
    let listener = TcpListener::from_std(socket.into())?;
    let addr = listener.local_addr()?;
    Ok(BoundHttp { listener, addr, ipv4 })
}

#[cfg(windows)]
fn exclusive_address(socket: &Socket) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{setsockopt, WSAGetLastError, SOL_SOCKET, SO_EXCLUSIVEADDRUSE};
    let enabled = 1i32;
    // SAFETY: socket is live, and the option reads exactly one initialized int.
    let result = unsafe {
        setsockopt(
            socket.as_raw_socket() as usize,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            (&raw const enabled).cast(),
            size_of_val(&enabled) as i32,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        // SAFETY: WSAGetLastError reads this thread's last socket error.
        Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }))
    }
}

struct Listeners {
    stop: watch::Sender<bool>,
    http: JoinHandle<Option<BoundHttp>>,
    ssdp: JoinHandle<()>,
}

impl Listeners {
    async fn stop(self) -> Option<BoundHttp> {
        self.stop.send_replace(true);
        let (http, _) = tokio::join!(self.http, self.ssdp);
        http.ok().flatten().filter(BoundHttp::is_healthy)
    }

    async fn stop_ssdp(self) {
        self.stop.send_replace(true);
        let _ = self.ssdp.await;
    }
}

const REBIND_BACKOFF: std::time::Duration = std::time::Duration::from_millis(200);

impl Network {
    fn listen(&mut self, bound: BoundHttp) -> Listeners {
        let (stop, stopped) = watch::channel(false);
        let endpoint = ssdp::HttpEndpoint { port: bound.addr.port(), ipv4: bound.ipv4 };
        let http = tokio::spawn(serve(bound, self.ctx.clone(), stopped.clone()));
        // Events before the new socket exists are covered by its initial announcement.
        self.refresh.borrow_and_update();
        let ssdp = tokio::spawn(ssdp::run(
            self.ctx.device.clone(),
            endpoint,
            self.ssdp_port,
            stopped,
            self.refresh.clone(),
            self.discovery_enabled.clone(),
            self.discovery.clone(),
        ));
        Listeners { stop, http, ssdp }
    }

    fn apply_bind(
        &mut self,
        result: io::Result<BoundHttp>,
        addr: &mut SocketAddr,
        running: &mut Option<Listeners>,
    ) -> io::Result<SocketAddr> {
        match result {
            Ok(bound) => {
                *addr = bound.addr;
                Discovery::update(&self.discovery, DiscoveryStatus::Checking, Some(addr.port()), Vec::new());
                *running = Some(self.listen(bound));
                Ok(*addr)
            }
            Err(error) => {
                Discovery::update(&self.discovery, DiscoveryStatus::HttpUnavailable, None, Vec::new());
                Err(error)
            }
        }
    }

    pub async fn run(mut self, bound: BoundHttp) {
        let mut addr = bound.addr;
        let mut running = Some(self.listen(bound));
        loop {
            let restart = if let Some(listeners) = running.as_mut() {
                tokio::select! {
                    biased;
                    _ = self.shutdown.changed() => None,
                    request = self.restart.recv() => request,
                    _ = &mut listeners.http => {
                        // Clear pre-failure refreshes before async teardown/backoff so any
                        // refresh arriving during recovery is preserved instead of swallowed.
                        self.refresh.borrow_and_update();
                        if let Some(listeners) = running.take() {
                            listeners.stop_ssdp().await;
                        }
                        if *self.shutdown.borrow() {
                            break;
                        }
                        Discovery::update(&self.discovery, DiscoveryStatus::Checking, None, Vec::new());
                        tokio::select! {
                            _ = self.shutdown.changed() => break,
                            _ = tokio::time::sleep(REBIND_BACKOFF) => {}
                        }
                        if let Err(error) = self.apply_bind(bind_http(addr, true), &mut addr, &mut running) {
                            tracing::warn!(%error, "http: couldn't rebind listener after failure");
                        }
                        continue;
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    _ = self.shutdown.changed() => None,
                    request = self.restart.recv() => request,
                    Ok(()) = self.refresh.changed() => {
                        if *self.shutdown.borrow() {
                            break;
                        }
                        if let Err(error) = self.apply_bind(bind_http(addr, true), &mut addr, &mut running) {
                            tracing::warn!(%error, "http: couldn't rebind listener on refresh");
                        }
                        continue;
                    }
                }
            };
            let Some(Restart { port, reply }) = restart else { break };
            let mut requested = addr;
            if let Some(port) = port {
                requested.set_port(port.get());
            }
            // A rejected port change must not disrupt the working listener.
            let prebound = if requested != addr {
                match bind_http(requested, false) {
                    Ok(bound) => Some(bound),
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        continue;
                    }
                }
            } else {
                None
            };
            // Clear stale pre-restart refreshes before stopping so a failed restart
            // does not immediately trigger a fallback rebind on an old refresh.
            self.refresh.borrow_and_update();
            let previous = match running.take() {
                Some(listeners) => listeners.stop().await,
                None => None,
            };
            // The old SSDP task has ended, so it cannot overwrite this snapshot.
            Discovery::update(&self.discovery, DiscoveryStatus::Checking, None, Vec::new());
            if *self.shutdown.borrow() {
                break;
            }
            // Keep ownership of a healthy TCP socket when restarting on the same
            // port. On BSD and Windows, recently closed connections can prevent
            // an exclusive listener from immediately rebinding that address.
            let result = match prebound.or(previous) {
                Some(bound) => Ok(bound),
                None => bind_http(requested, port.is_none()),
            };
            let _ = reply.send(self.apply_bind(result, &mut addr, &mut running));
        }
        if let Some(listeners) = running {
            drop(listeners.stop().await);
        }
        Discovery::update(&self.discovery, DiscoveryStatus::Disabled, None, Vec::new());
    }
}

/// Open connections served at once. A phone keeps one or two; past this a new
/// one is closed straight away, so a host that opens connections and never
/// finishes them can't use up the process's file descriptors.
const MAX_CONNECTIONS: usize = 64;
/// How long a client may take to send a request's headers, so an idle or
/// trickling connection (slowloris) gives its slot back.
const HEADER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub(crate) fn is_transient_accept_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock
            | io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::TimedOut
    )
}

async fn serve(bound: BoundHttp, ctx: Arc<http::Ctx>, mut stop: watch::Receiver<bool>) -> Option<BoundHttp> {
    let mut connections = JoinSet::new();
    let mut healthy = true;
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = connections.join_next(), if !connections.is_empty() => {},
            accepted = bound.listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(error) if is_transient_accept_error(&error) => continue,
                    Err(error) => {
                        tracing::warn!(%error, "http: listener failed; rebinding");
                        healthy = false;
                        break;
                    }
                };
                if connections.len() >= MAX_CONNECTIONS {
                    tracing::debug!(peer = %peer.ip(), "http: too many open connections; closing a new one");
                    drop(stream);
                    continue;
                }
                let ctx = ctx.clone();
                connections.spawn(async move {
                    let svc = service_fn(move |req| http::handle(req, ctx.clone(), peer));
                    let conn = http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(HEADER_TIMEOUT)
                        .serve_connection(TokioIo::new(stream), svc);
                    if let Err(e) = conn.await {
                        tracing::debug!(error = %e, "connection ended");
                    }
                });
            }
        }
    }
    connections.shutdown().await;
    healthy.then_some(bound)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_accept_errors_do_not_trigger_listener_rebind() {
        for kind in [
            io::ErrorKind::WouldBlock,
            io::ErrorKind::Interrupted,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::TimedOut,
        ] {
            assert!(is_transient_accept_error(&io::Error::new(kind, "transient")), "{kind:?}");
        }
        for kind in [io::ErrorKind::BrokenPipe, io::ErrorKind::InvalidInput, io::ErrorKind::Other] {
            assert!(!is_transient_accept_error(&io::Error::new(kind, "fatal")), "{kind:?}");
        }
    }

    #[tokio::test]
    async fn bound_http_reports_healthy_while_listening() {
        let bound = bind_http(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), false).unwrap();
        assert!(bound.is_healthy());
    }
}
