//! `castable-net`: the network layer around `castable-core`.
//!
//! [`start`] runs a DLNA MediaRenderer: an HTTP server (descriptions, SOAP
//! control, GENA events) and an SSDP agent (discovery). The platform's player
//! receives [`Command`]s from [`Receiver::commands`] and reports back through
//! [`Handle::player_event`].
//!
//! # Network trust
//!
//! DLNA HTTP control is unauthenticated. Run it only on a trusted network;
//! never forward its ports to the internet. The default HTTP bind accepts
//! connections on all IPv4 interfaces; disabling SSDP does not restrict HTTP.
//! The optional `fcast` adapter is likewise unauthenticated when a host opts
//! into it. For local-only embedding, bind `Config::http` to loopback and set
//! `Config::ssdp` to [`SsdpMode::Disabled`]. Start, refresh and restart do not change the
//! firewall, network profile or router. Only give the player media sources
//! from senders you trust: URL admission is not an outbound network sandbox.
//!
//! ```no_run
//! # async fn demo() -> std::io::Result<()> {
//! let mut rx = castable_net::start(castable_net::Config::named("Living room")).await?;
//! while let Some(cmd) = rx.commands.recv().await {
//!     println!("player should: {cmd:?}");
//! }
//! # Ok(()) }
//! ```

mod actor;
pub mod byterange;
pub mod enhance;
#[cfg(feature = "fcast")]
pub mod fcast;
mod gena;
mod http;
mod ingest;
mod network;
pub mod player;
pub mod profile;
mod proxy;
mod ssdp;

pub use castable_core::device::{NameError, MAX_NAME_CHARS};
pub use castable_core::{
    AudioInfo, BufferedRange, CastError, DeviceInfo, ErrorCategory, ErrorCode, Gen, MediaDescriptor, MediaInfo,
    MediaTrack, PlaybackError, PlaybackStatus, PlayerCommand, PlayerEvent, PlayerKey, ScreenAction, ScreenCommand,
    SenderCommand, TrackKind, TransportControl, TransportState, VideoInfo,
};
pub use enhance::{
    EnhanceConfig, EnhanceError, ExtractedFormat, Extraction, Extractor, PlayerCapabilities, Selection, StreamDelivery,
};
pub use player::{run, Control, Player};
pub use proxy::{GeneratedPlaylist, GeneratedRejection, GeneratedSource};
pub use ssdp::lan_ipv4_subnets;

/// This machine's address on the network senders use (the route to the
/// SSDP multicast group), for showing users where the receiver is.
pub fn local_ip() -> Option<std::net::IpAddr> {
    ssdp::local_ip_for(ssdp::MULTICAST.into())
}

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroU16;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, watch};

/// The HTTP port a receiver asks for first, so its address stays the same
/// between runs (people type it into senders that can add a receiver by hand).
pub const PREFERRED_PORT: u16 = 49494;

/// Which media loads the loopback stream proxy serves. Whenever it is on, it also
/// serves any load with sender headers except DASH, since these hosts' players
/// can't send them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StreamProxyMode {
    /// Loads keep their sender URLs.
    #[default]
    Disabled,
    /// Labelled HLS and MPEG-TS loads use the loopback proxy (ME-117), for
    /// WebView hosts whose players can only seek streams they may read cross-origin.
    HlsAndMpegTs,
    /// Labelled MPEG-TS loads use the loopback proxy while HLS stays direct,
    /// for a host whose native player owns HLS but whose WebView handles standalone TS.
    MpegTsOnly,
}

/// How SSDP discovery starts on a receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SsdpMode {
    /// Discovery off (tests, IP-only use, or builds without multicast entitlement).
    Disabled,
    /// Bind and announce on `port` right away.
    Active(u16),
    /// Hold UDP bind and multicast announcements on `port` until
    /// [`Handle::enable_discovery`] is called, so hosts that show a local-network
    /// permission primer (iOS) never trigger the OS alert ahead of it.
    Paused(u16),
}

impl Default for SsdpMode {
    fn default() -> Self {
        Self::Active(ssdp::PORT)
    }
}

impl SsdpMode {
    /// Pause discovery on the standard UPnP SSDP port (1900) until [`Handle::enable_discovery`].
    pub const fn paused() -> Self {
        Self::Paused(ssdp::PORT)
    }

    pub(crate) const fn port(self) -> Option<u16> {
        match self {
            Self::Disabled => None,
            Self::Active(port) | Self::Paused(port) => Some(port),
        }
    }

    pub(crate) const fn starts_enabled(self) -> bool {
        !matches!(self, Self::Paused(_))
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub name: String,
    /// The install's id (`profile::device_id`), which phones know it by. `None`
    /// derives one from the name (`profile::legacy_id`): fine for tests, but a
    /// rename then looks like a new device after a restart.
    pub uuid: Option<String>,
    /// Where the HTTP server listens. Port 0 picks a free port; any other port
    /// falls back to a free one when it's taken.
    pub http: SocketAddr,
    /// How SSDP discovery starts (`Active(1900)` by default).
    pub ssdp: SsdpMode,
    /// Which labelled sender loads are rewritten to loopback proxy URLs
    /// instead of the sender URL. Disabled by default: native players fetch
    /// sender URLs directly. This governs sender loads only — on desktop the
    /// proxy listener always binds, because receiver-generated playback
    /// (`Handle::activate_generated`) must be served for every player kind.
    pub stream_proxy: StreamProxyMode,
    /// Enhanced-quality playback through a user-installed extractor (ME-203).
    /// `None` (the default) makes the feature invisible: a page link plays
    /// exactly as the sender sent it. With `Some`, a cast whose URL is a page
    /// link (no direct media format) is first shown to the extractor; the
    /// best format the player can decode is turned into a byte-range HLS
    /// playlist served through the loopback proxy, and any failure falls back
    /// to the original load untouched. Ignored on mobile builds, which have
    /// neither the extractor process seam nor the proxy.
    pub enhance: Option<EnhanceConfig>,
}

impl Config {
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            uuid: None,
            http: SocketAddr::from((Ipv4Addr::UNSPECIFIED, PREFERRED_PORT)),
            ssdp: SsdpMode::default(),
            stream_proxy: StreamProxyMode::Disabled,
            enhance: None,
        }
    }
}

/// Local SSDP health. `Listening` does not imply another device can reach us.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryStatus {
    Checking,
    Disabled,
    NoNetwork,
    BindFailed,
    HttpUnavailable,
    MulticastUnavailable,
    Listening,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovery {
    pub status: DiscoveryStatus,
    /// Increases with each change so asynchronously delivered snapshots can be ordered.
    pub revision: u64,
    /// Actual TCP port, absent while rebinding or unable to listen.
    pub http_port: Option<u16>,
    /// Current IPv4 addresses for manual connection, not verified from another device.
    pub addresses: Vec<Ipv4Addr>,
}

impl Discovery {
    fn update(out: &watch::Sender<Self>, status: DiscoveryStatus, http_port: Option<u16>, addresses: Vec<Ipv4Addr>) {
        out.send_if_modified(|current| {
            if current.status == status && current.http_port == http_port && current.addresses == addresses {
                return false;
            }
            *current = Self { status, revision: current.revision + 1, http_port, addresses };
            true
        });
    }
}

/// A running receiver.
pub struct Receiver {
    /// What the player must do, in order.
    pub commands: mpsc::UnboundedReceiver<PlayerCommand>,
    /// The receiver's view (`castable_core::View` as JSON: what to show), updated on every change.
    /// An app draws its screen from this; `@castable/ui` renders it as is.
    pub views: watch::Receiver<Arc<str>>,
    /// Local SSDP health and current LAN addresses, separate from playback.
    pub discovery: watch::Receiver<Discovery>,
    pub handle: Handle,
    /// Initial listener address. Hosts that restart should read `discovery` for the current port.
    pub http_addr: SocketAddr,
    /// The loopback stream proxy's address. On desktop the listener binds
    /// whether or not `Config::stream_proxy` rewrites sender loads, because
    /// receiver-generated playback (see `Handle::activate_generated`) is
    /// served for every kind of player; `None` only when the bind failed or
    /// on mobile, where the proxy is a stub.
    pub stream_proxy_addr: Option<SocketAddr>,
    pub device: DeviceInfo,
}

/// Cheap to clone; used by the platform to report player events and to stop.
#[derive(Clone)]
pub struct Handle {
    actor: mpsc::UnboundedSender<actor::Msg>,
    shutdown: Arc<watch::Sender<bool>>,
    device: Arc<watch::Sender<DeviceInfo>>,
    refresh: Arc<watch::Sender<()>>,
    discovery_enabled: Arc<watch::Sender<bool>>,
    restart: mpsc::Sender<network::Restart>,
}

/// A failure of the sender connection itself, or the playback refusal the
/// shared session returned. `ReceiverUnavailable` means the receiver's actor
/// is gone (shutdown); it can never come back from a session transition, so
/// it is not part of [`PlaybackError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SenderError {
    #[error(transparent)]
    Playback(#[from] PlaybackError),
    #[error("receiver playback is unavailable")]
    ReceiverUnavailable,
}

/// Sends the actor a message that carries its own reply channel and waits for
/// the answer. `None` once the actor has stopped.
async fn ask<T>(
    actor: &mpsc::UnboundedSender<actor::Msg>,
    message: impl FnOnce(oneshot::Sender<T>) -> actor::Msg,
) -> Option<T> {
    let (reply, answer) = oneshot::channel();
    actor.send(message(reply)).ok()?;
    answer.await.ok()
}

/// Milliseconds since the Unix epoch, as clients count time; 0 before it.
pub(crate) fn epoch_ms(time: std::time::SystemTime) -> u64 {
    time.duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64)
}

/// A connection from an identified sender adapter. Dropping it releases
/// its control of the current cast while playback continues.
pub struct Sender {
    actor: mpsc::UnboundedSender<actor::Msg>,
    id: castable_core::SenderId,
}

impl Sender {
    /// Applies a transport command and queues its player effects before replying.
    /// Dropping the returned future does not retract a command already queued.
    pub async fn command(&self, command: SenderCommand) -> Result<(), SenderError> {
        Ok(self.ask(|reply| actor::Msg::SenderCommand { id: self.id.clone(), command, reply }).await??)
    }

    /// Reads the shared player state. Sender discovery and wire encoding
    /// belong to each adapter.
    pub async fn status(&self) -> Result<PlaybackStatus, SenderError> {
        self.ask(|reply| actor::Msg::PlaybackStatus { reply }).await
    }

    /// Sets the volume (0 to 100, capped). It belongs to the receiver, not the
    /// cast, so any sender may change it, as over DLNA.
    pub async fn set_volume(&self, volume: u8) -> Result<(), SenderError> {
        self.ask(|reply| actor::Msg::SetVolume { volume, reply }).await
    }

    /// Reads the receiver's volume (0 to 100).
    pub async fn volume(&self) -> Result<u8, SenderError> {
        self.ask(|reply| actor::Msg::Volume { reply }).await
    }

    async fn ask<T>(&self, message: impl FnOnce(oneshot::Sender<T>) -> actor::Msg) -> Result<T, SenderError> {
        ask(&self.actor, message).await.ok_or(SenderError::ReceiverUnavailable)
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        let _ = self.actor.send(actor::Msg::SenderDisconnected { id: self.id.clone() });
    }
}

impl Handle {
    /// Gives a protocol adapter a fresh sender identity for one connection.
    pub fn sender(&self) -> Sender {
        Sender { actor: self.actor.clone(), id: castable_core::SenderId::default() }
    }

    pub fn player_event(&self, event: PlayerEvent) {
        let _ = self.actor.send(actor::Msg::Player(event));
    }

    /// Re-enter loading after the route plan approved a pre-start retry.
    /// The command stream emits Stop for the old route, then Load for the
    /// selected route. Keep dropping events from the old attempt.
    /// Returns false if the cast was stopped, replaced or closed first.
    pub async fn retry_route(&self, permit: castable_core::routing::RouteRetry) -> bool {
        ask(&self.actor, |accepted| actor::Msg::RetryRoute { permit, accepted }).await.unwrap_or(false)
    }

    /// Registers a playlist the receiver generated itself (ME-202) as the
    /// live stream-proxy session and returns the loopback URL that serves
    /// it, for the caller to load into the player. The playlist text is the
    /// main document — nothing upstream exists for it — and each byte source
    /// is fetched by the proxy with its own registered headers: only
    /// Referer, User-Agent, Origin, Accept and Accept-Language survive
    /// (extractor metadata is per-format; cookies and authorization never
    /// enter a session). Every source must pass the cast host rule, or the
    /// whole registration is rejected and the live session is untouched.
    ///
    /// This replaces whatever session the proxy was serving, exactly like a
    /// new cast; a successful activation likewise retires a page-link load
    /// still waiting for enhancement, while a rejected one leaves it untouched.
    /// It works whatever `Config::stream_proxy` is set to: the
    /// mode governs sender loads, while generated playback must reach every
    /// kind of player, native ones included. Turning the returned URL into
    /// a load in the shared session is the caller's job (or, for page-link
    /// extraction, the enhancement pipeline's); the actor passes a load
    /// carrying this proxy's own URL through untouched, so it cannot revoke
    /// the registration it needs.
    pub async fn activate_generated(
        &self,
        playlist: &str,
        sources: &[GeneratedSource],
    ) -> Result<String, GeneratedRejection> {
        self.activate_generated_playlists(playlist, &[], sources).await
    }

    /// The same registration with generated sub-playlists (ME-203): a split
    /// video+audio enhancement's main document is a multivariant playlist
    /// naming media playlists the receiver generated too. Each entry is then
    /// served locally at its URL; nothing is ever fetched from it. The same
    /// host rule, bounds and replacement rules as [`Self::activate_generated`]
    /// apply.
    pub async fn activate_generated_playlists(
        &self,
        playlist: &str,
        playlists: &[GeneratedPlaylist],
        sources: &[GeneratedSource],
    ) -> Result<String, GeneratedRejection> {
        ask(&self.actor, |reply| actor::Msg::ActivateGenerated {
            playlist: playlist.to_owned(),
            playlists: playlists.to_vec(),
            sources: sources.to_vec(),
            reply,
        })
        .await
        .unwrap_or(Err(GeneratedRejection::Unavailable))
    }

    /// A press on the receiver's own screen (a button, a TV remote, a key).
    pub fn screen_command(&self, press: ScreenCommand) {
        let _ = self.actor.send(actor::Msg::Screen(press));
    }

    /// The unfinished videos the screen remembers: casting one again continues it.
    pub fn set_resume_points(&self, points: Vec<castable_core::ResumePoint>) {
        let _ = self.actor.send(actor::Msg::ResumePoints(points));
    }

    /// Plays a cast again from the screen's own memory of it (see `Renderer::replay`).
    pub fn replay(&self, media: castable_core::MediaDescriptor) {
        let _ = self.actor.send(actor::Msg::Replay(Box::new(media)));
    }

    /// A player key (`castable_core::keys`), acted on with what's shown now:
    /// for screens that send keys rather than build presses (the CLI).
    pub fn key(&self, key: PlayerKey) {
        let _ = self.actor.send(actor::Msg::Key(key));
    }

    /// Renames the receiver while it runs: the description serves the new name
    /// and SSDP says byebye, then alive with a new description id, so senders
    /// list it again under the new name. Its identity (UDN) stays; a cast on
    /// screen keeps playing. Returns the name as senders will show it.
    pub fn rename(&self, name: &str) -> Result<String, NameError> {
        let name = castable_core::device::friendly_name(name)?;
        self.device.send_if_modified(|device| {
            let changed = device.friendly_name != name;
            if changed {
                *device = device.renamed(name.clone());
            }
            changed
        });
        Ok(name)
    }

    /// The receiver as senders see it now (its name changes with `rename`).
    pub fn device(&self) -> DeviceInfo {
        self.device.borrow().clone()
    }

    /// Rejoin and announce after a permission or foreground change, without restarting playback.
    pub fn refresh_discovery(&self) {
        self.refresh.send_replace(());
    }

    /// Release a paused SSDP task (see [`SsdpMode::Paused`]) to bind and announce.
    /// Idempotent: calling it once discovery is already enabled is a no-op.
    pub fn enable_discovery(&self) {
        self.discovery_enabled.send_if_modified(|enabled| {
            if *enabled {
                return false;
            }
            *enabled = true;
            true
        });
    }

    /// Restart the HTTP serving task and SSDP without replacing the playback session or device ID.
    /// `None` retains the HTTP port while the socket is healthy. If the socket was lost,
    /// it tries the previous port first, then a free one if that port is occupied.
    /// A different explicit port is bound before either service is stopped.
    /// Returns the HTTP address; use `Receiver::discovery` for SSDP readiness.
    pub async fn restart_network(&self, port: Option<NonZeroU16>) -> io::Result<SocketAddr> {
        let stopped = || io::Error::new(io::ErrorKind::BrokenPipe, "receiver network is stopped");
        let (reply, result) = oneshot::channel();
        self.restart.send(network::Restart { port, reply }).await.map_err(|_| stopped())?;
        result.await.map_err(|_| stopped())?
    }

    /// Stops the servers and waits for the SSDP byebye attempt to finish.
    pub async fn shutdown(&self) {
        self.shutdown.send_replace(true);
        self.shutdown.closed().await;
    }
}

pub async fn start(config: Config) -> std::io::Result<Receiver> {
    let uuid = config.uuid.clone().unwrap_or_else(|| profile::legacy_id(&config.name));
    let name = castable_core::device::friendly_name(&config.name)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let device = DeviceInfo::new(name, uuid);
    let (device_tx, device_rx) = watch::channel(device.clone());
    let (cmd_tx, commands) = mpsc::unbounded_channel();
    let (views_tx, views) = watch::channel(Arc::from(""));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    // Bind the HTTP/DLNA listener before the proxy (ME-202): the proxy takes a
    // free loopback port next, and the OS must not be able to give it the
    // configured DLNA port — senders using the saved address would silently
    // stop connecting. Keeping `bound` open reserves that port.
    let bound = network::bind_http(config.http, true)?;
    // The proxy listener binds regardless of the rewrite mode (ME-202):
    // `stream_proxy` governs only which sender-cast loads are rewritten, while
    // receiver-generated playback must be served for every kind of player.
    // An idle listener serves nothing — every path 404s until a cast or a
    // generated registration activates a token. Mobile keeps the stub
    // behaviour: no listener, no TLS client, loads pass through.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let (proxy, stream_proxy_addr) = match proxy::Proxy::bind(config.stream_proxy).await {
        Ok((proxy, listener)) => {
            let addr = proxy.addr();
            tokio::spawn(proxy::serve_listener(listener, proxy.clone(), shutdown_rx.clone()));
            (Some(proxy), Some(addr))
        }
        Err(e) => {
            tracing::warn!(error = %e, "stream proxy unavailable; players get sender URLs directly");
            (None, None)
        }
    };
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let (proxy, stream_proxy_addr): (Option<std::sync::Arc<proxy::Proxy>>, Option<SocketAddr>) = (None, None);
    // Enhancement needs the proxy it registers with; mobile has neither
    // that nor a local extractor, so the config is ignored there. The host's
    // config passes through untouched (ME-203): it describes local
    // extraction only. Beside it stands the ingestion endpoint's extraction
    // store (ME-204), the receiver's own on desktop — a phone-supplied
    // bundle enhances whether or not the host configured an extractor, and
    // the store is what the gate claims first.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let enhance = if proxy.is_some() { config.enhance.clone().map(Arc::new) } else { None };
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let extractions = Some(Arc::new(ingest::Extractions::new()));
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let (enhance, extractions): (Option<Arc<EnhanceConfig>>, Option<Arc<ingest::Extractions>>) = (None, None);
    let actor = actor::Actor::spawn(proxy, enhance, extractions, cmd_tx, views_tx);

    let http_addr = bound.addr;
    let ctx = Arc::new(http::Ctx { device: device_rx, actor: actor.clone() });
    let ssdp_port = config.ssdp.port();
    let status = if ssdp_port.is_some() { DiscoveryStatus::Checking } else { DiscoveryStatus::Disabled };
    let (discovery_tx, discovery) =
        watch::channel(Discovery { status, revision: 0, http_port: Some(http_addr.port()), addresses: Vec::new() });
    let (refresh, refresh_rx) = watch::channel(());
    let (discovery_enabled, discovery_enabled_rx) = watch::channel(config.ssdp.starts_enabled());
    let (restart, requests) = mpsc::channel(1);
    let network = network::Network {
        ctx,
        ssdp_port,
        discovery: discovery_tx,
        refresh: refresh_rx,
        discovery_enabled: discovery_enabled_rx,
        shutdown: shutdown_rx,
        restart: requests,
    };
    tokio::spawn(network.run(bound));
    tracing::info!(name = %device.friendly_name, udn = %device.udn, %http_addr, "receiver started");
    Ok(Receiver {
        commands,
        views,
        discovery,
        handle: Handle {
            actor,
            shutdown: Arc::new(shutdown_tx),
            device: Arc::new(device_tx),
            refresh: Arc::new(refresh),
            discovery_enabled: Arc::new(discovery_enabled),
            restart,
        },
        http_addr,
        stream_proxy_addr,
        device,
    })
}
