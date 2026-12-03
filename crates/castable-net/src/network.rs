use crate::{http, ssdp, Discovery, DiscoveryStatus};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::io;
use std::net::SocketAddr;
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
    pub shutdown: watch::Receiver<bool>,
    pub restart: mpsc::Receiver<Restart>,
}

pub(crate) async fn bind_http(addr: SocketAddr, fallback: bool) -> io::Result<(TcpListener, SocketAddr)> {
    let listener = match TcpListener::bind(addr).await {
        Err(e) if fallback && e.kind() == io::ErrorKind::AddrInUse && addr.port() != 0 => {
            tracing::warn!(port = addr.port(), "HTTP port taken; using a free one");
            TcpListener::bind(SocketAddr::new(addr.ip(), 0)).await?
        }
        bound => bound?,
    };
    let local = listener.local_addr()?;
    Ok((listener, local))
}

struct Listeners {
    stop: watch::Sender<bool>,
    http: JoinHandle<()>,
    ssdp: JoinHandle<()>,
}

impl Listeners {
    async fn stop(self) {
        self.stop.send_replace(true);
        let _ = tokio::join!(self.http, self.ssdp);
    }
}

impl Network {
    fn listen(&mut self, listener: TcpListener, addr: SocketAddr) -> Listeners {
        let (stop, stopped) = watch::channel(false);
        let http = tokio::spawn(serve(listener, self.ctx.clone(), stopped.clone()));
        // Events before the new socket exists are covered by its initial announcement.
        self.refresh.borrow_and_update();
        let ssdp = tokio::spawn(ssdp::run(
            self.ctx.device.clone(),
            addr,
            self.ssdp_port,
            stopped,
            self.refresh.clone(),
            self.discovery.clone(),
        ));
        Listeners { stop, http, ssdp }
    }

    pub async fn run(mut self, listener: TcpListener, mut addr: SocketAddr) {
        let mut running = Some(self.listen(listener, addr));
        loop {
            let restart = tokio::select! {
                biased;
                _ = self.shutdown.changed() => None,
                request = self.restart.recv() => request,
            };
            let Some(Restart { port, reply }) = restart else { break };
            let requested = SocketAddr::new(addr.ip(), port.map_or(addr.port(), NonZeroU16::get));
            // A rejected port change must not disrupt the working listener.
            let prebound = if requested != addr {
                match bind_http(requested, false).await {
                    Ok(bound) => Some(bound),
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        continue;
                    }
                }
            } else {
                None
            };
            if let Some(listeners) = running.take() {
                listeners.stop().await;
            }
            // The old SSDP task has ended, so it cannot overwrite this snapshot.
            Discovery::update(&self.discovery, DiscoveryStatus::Checking, None, Vec::new());
            if *self.shutdown.borrow() {
                break;
            }
            let result = match prebound {
                Some(bound) => Ok(bound),
                None => bind_http(requested, port.is_none()).await,
            };
            match result {
                Ok((listener, bound)) => {
                    addr = bound;
                    Discovery::update(&self.discovery, DiscoveryStatus::Checking, Some(addr.port()), Vec::new());
                    running = Some(self.listen(listener, addr));
                    let _ = reply.send(Ok(addr));
                }
                Err(error) => {
                    Discovery::update(&self.discovery, DiscoveryStatus::HttpUnavailable, None, Vec::new());
                    let _ = reply.send(Err(error));
                }
            }
        }
        if let Some(listeners) = running {
            listeners.stop().await;
        }
    }
}

async fn serve(listener: TcpListener, ctx: Arc<http::Ctx>, mut stop: watch::Receiver<bool>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = connections.join_next(), if !connections.is_empty() => {},
            accepted = listener.accept() => {
                let Ok((stream, peer)) = accepted else { continue };
                let ctx = ctx.clone();
                connections.spawn(async move {
                    let svc = service_fn(move |req| http::handle(req, ctx.clone(), peer));
                    if let Err(e) = http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await {
                        tracing::debug!(error = %e, "connection ended");
                    }
                });
            }
        }
    }
    drop(listener);
    connections.shutdown().await;
}
