//! One task owns the renderer and the subscriptions. Everything else talks to
//! it through [`Msg`], so there are no locks and every change is ordered.

use crate::gena::{Delivery, SubscribeRequest, Subscriptions};
use castable_core::{
    Action, ErrorCode, PlaybackError, PlaybackStatus, PlayerCommand, PlayerEvent, PlayerKey, Renderer, Reply,
    ScreenAction, ScreenCommand, SenderCommand, SenderId, Service, TransportState, UpnpError,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};

pub type Out = Vec<(&'static str, String)>;

/// Every request the actor serves. A discriminated union: each variant
/// carries its own reply channel, typed for its answer.
#[derive(Debug)]
pub enum Msg {
    Act {
        action: Action,
        reply: oneshot::Sender<Result<Out, UpnpError>>,
    },
    SenderCommand {
        id: SenderId,
        command: SenderCommand,
        reply: oneshot::Sender<Result<(), PlaybackError>>,
    },
    PlaybackStatus {
        reply: oneshot::Sender<PlaybackStatus>,
    },
    SenderDisconnected {
        id: SenderId,
    },
    Player(PlayerEvent),
    RetryRoute {
        permit: castable_core::routing::RouteRetry,
        accepted: oneshot::Sender<bool>,
    },
    /// Registers a receiver-generated playlist with the stream proxy
    /// (ME-202) and answers with its loopback URL. In-process only: no
    /// sender or DLNA route reaches this, by construction.
    ActivateGenerated {
        playlist: String,
        sources: Vec<crate::proxy::GeneratedSource>,
        reply: oneshot::Sender<Result<String, crate::proxy::GeneratedRejection>>,
    },
    Screen(ScreenCommand),
    /// A remembered cast, played again from the screen.
    Replay(Box<castable_core::MediaDescriptor>),
    /// A player key, turned into a press on what's shown now.
    Key(PlayerKey),
    Subscribe {
        service: Service,
        req: SubscribeRequest,
        /// Where the request came from: a new subscription's CALLBACK must be this address.
        peer: std::net::IpAddr,
        reply: oneshot::Sender<Option<(String, Duration)>>,
    },
    /// A subscriber failed too many deliveries in a row: stop sending to it.
    DropSubscriber {
        sid: String,
    },
    /// A sleep timer ran out; `timer` says which one (a newer one replaces it).
    SleepTimerEnded {
        timer: u64,
    },
    Unsubscribe {
        sid: String,
        reply: oneshot::Sender<bool>,
    },
}

pub struct Actor {
    renderer: Renderer,
    /// The last transport state logged, so each change is logged once.
    logged_state: TransportState,
    subs: Subscriptions,
    /// The loopback stream proxy, when its listener bound (always on
    /// desktop; see `start`). The actor registers each load's sender URL
    /// with it and rewrites the load; see `apply`.
    proxy: Option<Arc<crate::proxy::Proxy>>,
    commands: mpsc::UnboundedSender<PlayerCommand>,
    notifier: mpsc::UnboundedSender<Outbound>,
    /// The current view as JSON, for an app that draws the receiver's screen.
    views: watch::Sender<Arc<str>>,
    /// To post to itself (the sleep timer's end); weak, so the actor still ends with its senders.
    me: mpsc::WeakUnboundedSender<Msg>,
    /// The current sleep timer's number; 0 when none is set.
    /// Ids for sleep timers: only ever counts up, so a cancelled timer's
    /// still-sleeping task can never match a later one.
    timers: u64,
    /// The running sleep timer's id, if one is set.
    sleep_timer: Option<u64>,
}

impl Actor {
    pub fn spawn(
        proxy: Option<Arc<crate::proxy::Proxy>>,
        commands: mpsc::UnboundedSender<PlayerCommand>,
        views: watch::Sender<Arc<str>>,
    ) -> mpsc::UnboundedSender<Msg> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (notifier, notify_rx) = mpsc::unbounded_channel();
        tokio::spawn(deliver_all(notify_rx, tx.downgrade()));
        let mut actor = Actor {
            renderer: Renderer::new(),
            logged_state: TransportState::NoMediaPresent,
            subs: Subscriptions::default(),
            commands,
            notifier,
            views,
            proxy,
            me: tx.downgrade(),
            timers: 0,
            sleep_timer: None,
        };
        actor.publish();
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                actor.handle(msg);
                actor.publish();
            }
        });
        tx
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Act { action, reply } => {
                let name = action.name();
                if action.is_query() {
                    tracing::debug!(action = name, "control");
                } else {
                    tracing::info!(action = name, "control");
                }
                let result = self.renderer.act(action).map(|r| self.apply(r));
                if let Err(e) = &result {
                    let code = ErrorCode::from(e);
                    tracing::info!(action = name, code = %code.id(), error = code.name(), category = code.category().name(), summary = code.summary(), upnp = e.code(), "control refused");
                }
                let _ = reply.send(result);
            }
            Msg::SenderCommand { id, command, reply } => {
                let kind = command.kind();
                tracing::info!(command = kind, "sender control");
                let result = self.renderer.sender_command(id, command).map(|r| {
                    self.apply(r);
                });
                if let Err(error) = &result {
                    let code = ErrorCode::from(error);
                    tracing::info!(command = kind, code = %code.id(), error = code.name(), detail = %error, "sender control refused");
                }
                let _ = reply.send(result);
            }
            Msg::PlaybackStatus { reply } => {
                let _ = reply.send(self.renderer.session().playback_status());
            }
            Msg::SenderDisconnected { id } => {
                let reply = self.renderer.sender_disconnected(&id);
                self.apply(reply);
            }
            Msg::Player(event) => {
                let (kind, gen) = (event.kind(), event.gen().0);
                if let PlayerEvent::Progress { position, duration, .. } = &event {
                    tracing::trace!(
                        event = kind,
                        gen,
                        position_s = position.as_secs_f64(),
                        duration_s = duration.map(|d| d.as_secs_f64()),
                        "player event"
                    );
                } else if let PlayerEvent::DownloadSpeed { bps, .. } = &event {
                    tracing::trace!(event = kind, gen, download_bps = bps, "player event");
                } else if let PlayerEvent::BufferedSeekRanges { ranges, .. } = &event {
                    tracing::trace!(event = kind, gen, count = ranges.len(), "player event");
                } else if let PlayerEvent::Info { info, .. } = &event {
                    log_info(gen, info);
                } else if let PlayerEvent::LoadFailed { error, .. } = &event {
                    let c = error.code;
                    tracing::warn!(
                        event = kind,
                        gen,
                        code = %c.id(),
                        error = c.name(),
                        category = c.category().name(),
                        detail = error.detail.as_deref().unwrap_or(""),
                        summary = c.summary(),
                        "player event"
                    );
                } else {
                    tracing::info!(event = kind, gen, "player event");
                }
                let reply = self.renderer.on_player(event);
                self.apply(reply);
            }
            Msg::RetryRoute { permit, accepted } => {
                let reply = self.renderer.retry_route(permit);
                let queued = !reply.commands.is_empty();
                self.apply(reply);
                let _ = accepted.send(queued);
            }
            Msg::ActivateGenerated { playlist, sources, reply } => {
                // No cast generation: generated playback is not a sender
                // cast, and activation always replaces the live session.
                // Sources and playlist are never logged.
                let result = match &self.proxy {
                    Some(proxy) => proxy.activate_generated(0, &playlist, &sources),
                    None => Err(crate::proxy::GeneratedRejection::Unavailable),
                };
                let _ = reply.send(result);
            }
            Msg::Screen(ScreenCommand { command: ScreenAction::SetSleepTimer { minutes }, .. }) => {
                tracing::info!(command = "sleep_timer", minutes, "screen press");
                self.set_sleep_timer(minutes);
            }
            Msg::SleepTimerEnded { timer } if Some(timer) == self.sleep_timer => {
                tracing::info!("sleep timer ended: pausing");
                self.sleep_timer = None;
                self.renderer.set_sleep_timer(None);
                // Pause, not stop: the position stays for the morning.
                if let Some(gen) = self.renderer.session().cast().map(|c| c.gen) {
                    if let Ok(reply) = self.renderer.on_screen(ScreenCommand { gen, command: ScreenAction::Pause }) {
                        self.apply(reply);
                    }
                }
            }
            Msg::SleepTimerEnded { .. } => {} // replaced or cancelled
            Msg::Key(key) => {
                let gen = self.renderer.session().cast().map_or(0, |c| c.gen.0);
                match self.renderer.key_action(key) {
                    Some(command) => self.handle(Msg::Screen(ScreenCommand { gen: castable_core::Gen(gen), command })),
                    // Info, so a screen can say why nothing happened.
                    None => {
                        tracing::info!(
                            key = key.name(),
                            reason = self.renderer.key_refusal(key),
                            "key does nothing now"
                        )
                    }
                }
            }
            Msg::Replay(media) => match self.renderer.replay(*media) {
                Ok(reply) => {
                    self.apply(reply);
                }
                Err(error) => {
                    let code = ErrorCode::from(&error);
                    tracing::info!(code = %code.id(), error = code.name(), detail = %error, "replay refused");
                }
            },
            Msg::Screen(press) => {
                let (command, gen) = (press.command.kind(), press.gen.0);
                tracing::info!(command, gen, "screen press");
                match self.renderer.on_screen(press) {
                    Ok(reply) => {
                        self.apply(reply);
                    }
                    Err(error) => {
                        let code = ErrorCode::from(&error);
                        tracing::info!(command, code = %code.id(), error = code.name(), category = code.category().name(), summary = code.summary(), "screen press refused");
                    }
                }
            }
            Msg::Subscribe { service, req, peer, reply } => {
                let renew = matches!(req, SubscribeRequest::Renew { .. });
                let granted = self.subs.subscribe(service, req, peer, Instant::now());
                match &granted {
                    Ok((sid, timeout)) => {
                        tracing::info!(service = service.id(), sid = %sid, renew, timeout_s = timeout.as_secs(), "subscribed");
                        if !renew {
                            // The initial event, with the full state, goes to the new subscriber only
                            // (its delivery waits for the SUBSCRIBE reply: see `deliver_to`).
                            self.notify(service, Some(sid));
                        }
                    }
                    Err(why) => {
                        tracing::info!(service = service.id(), renew, peer = %peer, reason = why.as_str(), "subscription refused")
                    }
                }
                let _ = reply.send(granted.ok());
                self.end_workers();
            }
            Msg::DropSubscriber { sid } => {
                if self.subs.unsubscribe(&sid) {
                    tracing::warn!(sid = %sid, "subscriber unreachable; subscription dropped");
                }
                self.end_workers();
            }
            Msg::Unsubscribe { sid, reply } => {
                let removed = self.subs.unsubscribe(&sid);
                tracing::info!(sid = %sid, removed, "unsubscribed");
                let _ = reply.send(removed);
                self.end_workers();
            }
        }
    }

    /// Forwards commands to the platform and events to subscribers; returns
    /// the SOAP output arguments.
    fn apply(&mut self, reply: Reply) -> Out {
        for c in reply.commands {
            let mut c = c;
            // The proxy is fed only here, from commands the session
            // itself produced: a load is registered and rewritten to its
            // loopback URL, and Close (or a load the proxy does not
            // serve) revokes the token. Stop keeps the session, so media
            // already loaded stays playable. One exception (ME-202): a
            // load already carrying this proxy's own live URL is
            // receiver-generated playback whose registration happened
            // before the load existed; it passes through untouched, or
            // the revoke for an ineligible URL would kill the very
            // session the load needs.
            match &mut c {
                PlayerCommand::Load { gen, media } => {
                    if let Some(proxy) = &self.proxy {
                        if proxy.owns(&media.url) {
                            // Already registered; nothing to rewrite.
                        } else if proxy.eligible(media) {
                            rewrite_media_for_proxy(media, proxy.activate(gen.0, media));
                        } else {
                            proxy.revoke();
                        }
                    }
                }
                PlayerCommand::Close => {
                    if let Some(proxy) = &self.proxy {
                        proxy.revoke();
                    }
                }
                _ => {}
            }
            log_command(&c);
            let _ = self.commands.send(c);
        }
        let state = self.renderer.session().transport_state();
        if state != self.logged_state {
            let gen = self.renderer.session().cast().map(|c| c.gen.0);
            tracing::info!(from = self.logged_state.as_str(), to = state.as_str(), gen, "transport");
            self.logged_state = state;
        }
        for service in reply.notify {
            self.notify(service, None);
        }
        reply.out
    }

    /// Sends the view to watchers if it changed (a phone polling its state
    /// changes nothing, so nothing is sent).
    /// Starts (or replaces, or with `None` cancels) the sleep timer.
    fn set_sleep_timer(&mut self, minutes: Option<u32>) {
        let Some(minutes) = minutes.filter(|m| *m > 0) else {
            self.sleep_timer = None;
            self.renderer.set_sleep_timer(None);
            return;
        };
        self.timers += 1;
        self.sleep_timer = Some(self.timers);
        let after = Duration::from_secs(u64::from(minutes) * 60);
        let ends = std::time::SystemTime::now() + after;
        let ends_ms = ends.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        self.renderer.set_sleep_timer(Some(ends_ms));
        let (timer, me) = (self.timers, self.me.clone());
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            if let Some(me) = me.upgrade() {
                let _ = me.send(Msg::SleepTimerEnded { timer });
            }
        });
    }

    fn publish(&self) {
        let Ok(json) = serde_json::to_string(&self.renderer.view()) else { return };
        self.views.send_if_modified(|current| {
            let changed = **current != *json;
            if changed {
                *current = json.into();
            }
            changed
        });
    }

    fn notify(&mut self, service: Service, only: Option<&str>) {
        let body = self.renderer.last_change(service);
        for d in self.subs.deliveries(service, only, &body, Instant::now()) {
            let _ = self.notifier.send(Outbound::Deliver(d));
        }
        self.end_workers();
    }

    /// Ends the delivery workers of subscriptions that ended (unsubscribed,
    /// dropped or expired), so they don't outlive them.
    fn end_workers(&mut self) {
        for sid in self.subs.take_ended() {
            let _ = self.notifier.send(Outbound::End(sid));
        }
    }
}

/// One line per command, as named fields (no Debug dump of the media).
/// One line per report, every field named, plus a summary for people:
/// "1080p · 1920×1080 · H.264 · 23.98 fps · 5.2 Mb/s | AAC · 48 kHz · stereo".
fn log_info(gen: u64, i: &castable_core::MediaInfo) {
    let (v, a) = (i.video.clone().unwrap_or_default(), i.audio.clone().unwrap_or_default());
    tracing::info!(
        event = "info",
        gen,
        resolution = i.resolution_label().unwrap_or_default(),
        width = v.width,
        height = v.height,
        video_codec = v.codec.as_deref().unwrap_or(""),
        fps = v.fps,
        video_bps = v.bitrate_bps,
        hdr = v.hdr.as_deref().unwrap_or(""),
        pixel_format = v.pixel_format.as_deref().unwrap_or(""),
        audio_codec = a.codec.as_deref().unwrap_or(""),
        sample_rate_hz = a.sample_rate_hz,
        channels = a.channels,
        audio_bps = a.bitrate_bps,
        container = i.container.as_deref().unwrap_or(""),
        bitrate_bps = i.bitrate_bps,
        decoder = i.decoder.as_deref().unwrap_or(""),
        summary = %i.summary(),
        "media info"
    );
}

/// Rewrites a proxied load without losing the metadata the direct URL
/// implied. The fallback display title is materialized before the opaque
/// bearer-token path replaces the sender URL, and the container MIME survives
/// the loss of the original filename suffix.
fn rewrite_media_for_proxy(media: &mut castable_core::MediaDescriptor, proxy_url: String) {
    let canonical_mime = media.canonical_format_mime();
    let display_title = media.display_title();
    media.url = proxy_url;
    if media.title.as_deref().map(str::trim).is_none_or(str::is_empty) {
        media.title = Some(display_title);
    }
    if let Some(mime) = canonical_mime {
        media.mime = Some(mime.to_owned());
    }
}

/// What a load URL may show in logs: a proxied loopback URL carries the
/// per-cast bearer token in its path, so only its origin is logged.
fn shown_url(url: &str) -> String {
    crate::proxy::redacted_proxy_url(url).unwrap_or_else(|| url.to_owned())
}

fn log_command(c: &PlayerCommand) {
    match c {
        PlayerCommand::Load { gen, media } => {
            let shown = shown_url(&media.url);
            tracing::info!(
                command = "load",
                gen = gen.0,
                url = %shown,
                title = %media.display_title(),
                host = %media.host(),
                format = media.format().unwrap_or(""),
                kind = ?media.kind,
                mime = media.mime.as_deref().unwrap_or(""),
                live = media.is_live(),
                headers = media.headers.len(),
                "player command"
            )
        }
        PlayerCommand::Seek { to } => tracing::info!(command = "seek", to_s = to.as_secs_f64(), "player command"),
        PlayerCommand::SeekBuffered { id, from, to } => {
            tracing::info!(
                command = "seek_buffered",
                id,
                from_s = from.as_secs_f64(),
                to_s = to.as_secs_f64(),
                "player command"
            )
        }
        PlayerCommand::Close => tracing::info!(command = "close", "player command"),
        PlayerCommand::Play => tracing::info!(command = "play", "player command"),
        PlayerCommand::Pause => tracing::info!(command = "pause", "player command"),
        PlayerCommand::Stop => tracing::info!(command = "stop", "player command"),
        PlayerCommand::SetVolume { volume } => tracing::info!(command = "volume", volume, "player command"),
        PlayerCommand::SetMuted { muted } => tracing::info!(command = "mute", muted, "player command"),
        PlayerCommand::SetRate { rate } => tracing::info!(command = "rate", rate, "player command"),
        PlayerCommand::SelectTrack { kind, id } => {
            tracing::info!(command = "track", kind = ?kind, id = id.as_deref().unwrap_or("none"), "player command")
        }
    }
}

/// Events a subscriber may have waiting; past this it's stuck, and dropped.
const QUEUE: usize = 16;
/// Failed deliveries in a row before a subscriber is dropped.
const FAILURES: u32 = 3;
/// How long the first event waits, so it reaches the subscriber after the
/// SUBSCRIBE reply that carries its SID (UPnP's order; strict control points
/// drop an event for a SID they don't know yet).
const INITIAL_DELAY: Duration = Duration::from_millis(200);

/// What the actor hands the delivery side.
#[derive(Debug)]
enum Outbound {
    /// A NOTIFY for one subscriber.
    Deliver(Delivery),
    /// The subscription ended: its worker sends what it has queued and stops.
    End(String),
}

/// Hands each NOTIFY to its subscriber's own queue: events reach a subscriber
/// in order, and a slow or unreachable one doesn't hold up the others. A
/// worker lives exactly as long as its subscription: `End` drops its queue.
async fn deliver_all(mut rx: mpsc::UnboundedReceiver<Outbound>, actor: mpsc::WeakUnboundedSender<Msg>) {
    let mut queues: HashMap<String, mpsc::Sender<Delivery>> = HashMap::new();
    while let Some(out) = rx.recv().await {
        let d = match out {
            Outbound::Deliver(d) => d,
            Outbound::End(sid) => {
                queues.remove(&sid);
                continue;
            }
        };
        queues.retain(|_, q| !q.is_closed());
        let queue = queues.entry(d.sid.clone()).or_insert_with(|| {
            let (tx, rx) = mpsc::channel(QUEUE);
            tokio::spawn(deliver_to(d.sid.clone(), rx, actor.clone()));
            tx
        });
        if let Err(mpsc::error::TrySendError::Full(d)) = queue.try_send(d) {
            tracing::warn!(sid = %d.sid, "subscriber's events backed up");
            drop_subscriber(&actor, &d.sid);
        }
    }
}

/// One subscriber's events, in order. Ends when its queue closes (the
/// subscription ended); asks the actor to drop the subscription after
/// repeated failures.
async fn deliver_to(sid: String, mut rx: mpsc::Receiver<Delivery>, actor: mpsc::WeakUnboundedSender<Msg>) {
    let mut failures = 0;
    while let Some(d) = rx.recv().await {
        if d.seq == 0 {
            tokio::time::sleep(INITIAL_DELAY).await;
        }
        match tokio::time::timeout(Duration::from_secs(3), deliver(&d)).await {
            Ok(Ok(())) => failures = 0,
            outcome => {
                let error = outcome
                    .map_or_else(|_| "timed out".to_owned(), |r| r.err().map(|e| e.to_string()).unwrap_or_default());
                tracing::warn!(sid = %d.sid, seq = d.seq, host = %d.callback.host, error = %error, "event delivery failed");
                failures += 1;
                if failures >= FAILURES {
                    drop_subscriber(&actor, &sid);
                    return;
                }
            }
        }
    }
}

fn drop_subscriber(actor: &mpsc::WeakUnboundedSender<Msg>, sid: &str) {
    if let Some(actor) = actor.upgrade() {
        let _ = actor.send(Msg::DropSubscriber { sid: sid.to_owned() });
    }
}

async fn deliver(d: &Delivery) -> std::io::Result<()> {
    let mut stream = TcpStream::connect((d.callback.host.as_str(), d.callback.port)).await?;
    stream.write_all(d.request().as_bytes()).await?;
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf).await?; // wait for the subscriber's "200 OK"
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gena::Callback;
    use tokio::net::TcpListener;

    /// Accepts NOTIFYs and answers 200, counting them.
    async fn subscriber() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let got = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = got.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
            }
        });
        (port, got)
    }

    fn delivery(sid: &str, port: u16) -> Outbound {
        Outbound::Deliver(Delivery {
            sid: sid.into(),
            seq: 1,
            callback: Callback { host: "127.0.0.1".into(), port, path: "/".into() },
            body: "<e/>".into(),
        })
    }

    #[tokio::test]
    async fn a_worker_ends_with_its_subscription() {
        let (port, got) = subscriber().await;
        let (tx, rx) = mpsc::unbounded_channel();
        let (actor, _actor_rx) = mpsc::unbounded_channel::<Msg>();
        tokio::spawn(deliver_all(rx, actor.downgrade()));
        let metrics = tokio::runtime::Handle::current().metrics();
        let before = metrics.num_alive_tasks();
        for i in 0..50 {
            tx.send(delivery(&format!("uuid:{i}"), port)).unwrap();
        }
        while got.load(std::sync::atomic::Ordering::SeqCst) < 50 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(metrics.num_alive_tasks() >= before + 50, "one worker per subscriber");
        for i in 0..50 {
            tx.send(Outbound::End(format!("uuid:{i}"))).unwrap();
        }
        for _ in 0..200 {
            if metrics.num_alive_tasks() <= before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(metrics.num_alive_tasks() <= before, "ended subscriptions leave no workers");
    }
    #[test]
    fn proxy_rewrite_preserves_the_direct_url_display_title_and_container() {
        let mut media =
            castable_core::MediaDescriptor::video("https://media.example.com/Sample%20Feed.mts?token=secret");
        rewrite_media_for_proxy(&mut media, "http://127.0.0.1:49152/p/0123456789abcdef0123456789abcdef".into());
        assert_eq!(media.title.as_deref(), Some("Sample Feed"));
        assert_eq!(media.mime.as_deref(), Some("video/mp2t"));
        assert_eq!(media.display_title(), "Sample Feed");
        assert!(!media.display_title().contains("0123456789abcdef"));

        let mut titled = castable_core::MediaDescriptor::video("https://media.example.com/other.mts");
        titled.title = Some("Sender Title".into());
        rewrite_media_for_proxy(&mut titled, "http://127.0.0.1:49152/p/fedcba9876543210fedcba9876543210".into());
        assert_eq!(titled.title.as_deref(), Some("Sender Title"));
    }

    #[tokio::test]
    async fn a_generated_load_passes_through_without_revoking_itself() {
        let (proxy, _listener) = crate::proxy::Proxy::bind(crate::StreamProxyMode::Disabled).await.unwrap();
        let url = proxy
            .activate_generated(
                0,
                "#EXTM3U\n#EXT-X-VERSION:7\nhttps://media.example.com/media.mp4\n#EXT-X-ENDLIST\n",
                &[crate::proxy::GeneratedSource { url: "https://media.example.com/media.mp4".into(), headers: vec![] }],
            )
            .unwrap();
        let (commands, mut commands_rx) = mpsc::unbounded_channel();
        let (notifier, _notify_rx) = mpsc::unbounded_channel();
        let (views, _views_rx) = watch::channel(Arc::from(""));
        let (me, _me_rx) = mpsc::unbounded_channel::<Msg>();
        let mut actor = Actor {
            renderer: Renderer::new(),
            logged_state: TransportState::NoMediaPresent,
            subs: Subscriptions::default(),
            proxy: Some(proxy.clone()),
            commands,
            notifier,
            views,
            me: me.downgrade(),
            timers: 0,
            sleep_timer: None,
        };
        let load = |url: &str| Reply {
            out: Vec::new(),
            commands: vec![PlayerCommand::Load {
                gen: castable_core::Gen(1),
                media: castable_core::MediaDescriptor::video(url.to_owned()),
            }],
            notify: Vec::new(),
        };

        // The generated load carries the proxy's own URL: forwarding it must
        // not revoke the registration it depends on, and must not rewrite it.
        actor.apply(load(&url));
        match commands_rx.try_recv().unwrap() {
            PlayerCommand::Load { media, .. } => assert_eq!(media.url, url),
            other => panic!("expected the generated Load, got {other:?}"),
        }
        assert!(proxy.owns(&url), "generated session survives its own load");

        // A stale loopback path is not owned, and an ordinary ineligible
        // load still revokes a generated session a replacement cast ends.
        let stale = format!("{}/p/deadbeef", url.rsplit_once("/p/").unwrap().0);
        assert!(!proxy.owns(&stale));
        actor.apply(load("https://media.example.com/movie.mp4"));
        assert!(matches!(commands_rx.try_recv(), Ok(PlayerCommand::Load { .. })));
        assert!(!proxy.owns(&url), "replacement load revoked the generated token");
    }

    #[test]
    fn shown_url_redacts_proxy_tokens() {
        assert_eq!(
            shown_url("http://127.0.0.1:49152/p/0123456789abcdef0123456789abcdef"),
            "http://127.0.0.1:49152/p/…"
        );
        assert_eq!(
            shown_url("https://media.example.com/live.ts?token=abc"),
            "https://media.example.com/live.ts?token=abc"
        );
        assert_eq!(shown_url("http://127.0.0.1:9000/other"), "http://127.0.0.1:9000/other");
    }
}
