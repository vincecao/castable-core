//! The MediaRenderer: typed UPnP actions on top of the session.
//!
//! Requests are parsed once into [`Action`], a discriminated union, so every
//! later step works with typed values instead of strings.

use crate::descriptor::MediaDescriptor;
use crate::didl::descriptor_from;
use crate::error::UpnpError;
use crate::service::{sink_protocol_info, Service};
use crate::session::{
    Input, Phase, Playback, PlayerCommand, PlayerEvent, ScreenAction, ScreenCommand, SenderCommand, Session, View,
};
use crate::soap::RawCall;
use crate::time::{format_hms, parse_hms};
use crate::xml::escape;
use serde::Serialize;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    // AVTransport
    SetUri { uri: String, metadata: String },
    Play,
    Pause,
    Stop,
    Seek(Duration),
    GetTransportInfo,
    GetPositionInfo,
    GetMediaInfo,
    GetTransportSettings,
    GetCurrentTransportActions,
    GetDeviceCapabilities,
    // RenderingControl
    GetVolume,
    SetVolume(u8),
    GetMute,
    SetMute(bool),
    // ConnectionManager
    GetProtocolInfo,
    GetCurrentConnectionIds,
    GetCurrentConnectionInfo,
}

impl Action {
    /// The UPnP action name, for logs (no allocation).
    pub fn name(&self) -> &'static str {
        match self {
            Action::SetUri { .. } => "SetAVTransportURI",
            Action::Play => "Play",
            Action::Pause => "Pause",
            Action::Stop => "Stop",
            Action::Seek(_) => "Seek",
            Action::GetTransportInfo => "GetTransportInfo",
            Action::GetPositionInfo => "GetPositionInfo",
            Action::GetMediaInfo => "GetMediaInfo",
            Action::GetTransportSettings => "GetTransportSettings",
            Action::GetCurrentTransportActions => "GetCurrentTransportActions",
            Action::GetDeviceCapabilities => "GetDeviceCapabilities",
            Action::GetVolume => "GetVolume",
            Action::SetVolume(_) => "SetVolume",
            Action::GetMute => "GetMute",
            Action::SetMute(_) => "SetMute",
            Action::GetProtocolInfo => "GetProtocolInfo",
            Action::GetCurrentConnectionIds => "GetCurrentConnectionIDs",
            Action::GetCurrentConnectionInfo => "GetCurrentConnectionInfo",
        }
    }

    /// Actions that only read state: logged at debug, since senders poll them.
    pub fn is_query(&self) -> bool {
        self.name().starts_with("Get")
    }

    /// Types a raw SOAP call for `service`. Unknown actions and bad
    /// arguments become the matching UPnP error.
    pub fn parse(service: Service, call: &RawCall) -> Result<Action, UpnpError> {
        use Action as A;
        if service != Service::ConnectionManager && call.arg("InstanceID").is_some_and(|id| id.trim() != "0") {
            return Err(UpnpError::InvalidInstanceId);
        }
        let action = match (service, call.action.as_str()) {
            (Service::AvTransport, "SetAVTransportURI") => A::SetUri {
                uri: call.require("CurrentURI")?.trim().to_string(),
                metadata: call.arg("CurrentURIMetaData").unwrap_or_default().to_string(),
            },
            (Service::AvTransport, "Play") => A::Play,
            (Service::AvTransport, "Pause") => A::Pause,
            (Service::AvTransport, "Stop") => A::Stop,
            (Service::AvTransport, "Seek") => match call.require("Unit")? {
                "REL_TIME" | "ABS_TIME" => {
                    A::Seek(parse_hms(call.require("Target")?).ok_or(UpnpError::IllegalSeekTarget)?)
                }
                _ => return Err(UpnpError::SeekModeNotSupported),
            },
            (Service::AvTransport, "GetTransportInfo") => A::GetTransportInfo,
            (Service::AvTransport, "GetPositionInfo") => A::GetPositionInfo,
            (Service::AvTransport, "GetMediaInfo") => A::GetMediaInfo,
            (Service::AvTransport, "GetTransportSettings") => A::GetTransportSettings,
            (Service::AvTransport, "GetCurrentTransportActions") => A::GetCurrentTransportActions,
            (Service::AvTransport, "GetDeviceCapabilities") => A::GetDeviceCapabilities,
            (Service::RenderingControl, "GetVolume") => A::GetVolume,
            (Service::RenderingControl, "SetVolume") => {
                let v: u32 = call.require("DesiredVolume")?.trim().parse().map_err(|_| UpnpError::InvalidArgs)?;
                A::SetVolume(v.min(100) as u8)
            }
            (Service::RenderingControl, "GetMute") => A::GetMute,
            (Service::RenderingControl, "SetMute") => A::SetMute(match call.require("DesiredMute")?.trim() {
                "1" | "true" | "True" | "yes" => true,
                "0" | "false" | "False" | "no" => false,
                _ => return Err(UpnpError::InvalidArgs),
            }),
            (Service::ConnectionManager, "GetProtocolInfo") => A::GetProtocolInfo,
            (Service::ConnectionManager, "GetCurrentConnectionIDs") => A::GetCurrentConnectionIds,
            (Service::ConnectionManager, "GetCurrentConnectionInfo") => A::GetCurrentConnectionInfo,
            _ => return Err(UpnpError::InvalidAction),
        };
        Ok(action)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reply {
    /// Output arguments of the SOAP response, in SCPD order.
    pub out: Vec<(&'static str, String)>,
    pub commands: Vec<PlayerCommand>,
    /// Services whose evented state changed (send a LastChange to subscribers).
    pub notify: Vec<Service>,
}

/// The current track's fields as UPnP writes them.
struct Track {
    uri: String,
    duration: String,
    position: String,
    count: &'static str,
}

#[derive(Debug, Clone)]
pub struct Renderer {
    session: Session,
    /// The raw DIDL-Lite a sender gave with a URI, and that URI: echoed back
    /// while it's the current URI, so it goes with the media, not one load of
    /// it (a replay after a failed load or a closed window keeps it; a screen
    /// Close back to idle, or a new SetUri, ends it). Kept here rather than on
    /// `Cast` because `SenderCommand::SetUri` is the shared protocol type.
    metadata: Option<(String, String)>,
    volume: u8,
    muted: bool,
    /// When the sleep timer stops playback (Unix ms), as the receiver set it.
    sleep_ends_at_ms: Option<u64>,
}

impl Default for Renderer {
    fn default() -> Self {
        Self { session: Session::new(), metadata: None, volume: 50, muted: false, sleep_ends_at_ms: None }
    }
}

/// What the receiver's screen draws: the session's view, plus the
/// receiver-wide state a screen shows (volume, the sleep timer).
/// Mirrors `ReceiverView` in `packages/protocol`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiverView<'a> {
    #[serde(flatten)]
    pub session: View<'a>,
    pub volume: u8,
    pub muted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sleep_ends_at_ms: Option<u64>,
}

impl Renderer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn volume(&self) -> (u8, bool) {
        (self.volume, self.muted)
    }

    /// The screen's view (see [`ReceiverView`]).
    pub fn view(&self) -> ReceiverView<'_> {
        ReceiverView {
            session: self.session.view(),
            volume: self.volume,
            muted: self.muted,
            sleep_ends_at_ms: self.sleep_ends_at_ms,
        }
    }

    /// The receiver keeps the clock: it says when the sleep timer ends, or that it's off.
    pub fn set_sleep_timer(&mut self, ends_at_ms: Option<u64>) {
        self.sleep_ends_at_ms = ends_at_ms;
    }

    /// Runs one control action.
    pub fn act(&mut self, action: Action) -> Result<Reply, UpnpError> {
        use Action as A;
        let sender = |r: &mut Self, c: SenderCommand| r.drive(Input::Sender(c));
        Ok(match action {
            A::SetUri { uri, metadata } => {
                // Only web media: a URL is handed to a player (and `open`), so a
                // `file://`, an app scheme, a leading `-` (an option) or this
                // computer itself (`localhost`) is refused.
                let Some(url) = web_url(&uri) else {
                    return Err(UpnpError::InvalidArgs);
                };
                let mut media = descriptor_from(url, Some(&metadata));
                sanitize_artwork(&mut media);
                let reply = sender(self, SenderCommand::SetUri(media))?;
                self.metadata = Some((url.to_owned(), metadata));
                reply
            }
            A::Play => sender(self, SenderCommand::Play)?,
            A::Pause => sender(self, SenderCommand::Pause)?,
            A::Stop => sender(self, SenderCommand::Stop)?,
            A::Seek(to) => sender(self, SenderCommand::Seek { to })?,
            A::SetVolume(volume) => {
                self.mixer(PlayerCommand::SetVolume { volume }, volume != self.volume, |r| r.volume = volume)
            }
            A::SetMute(muted) => {
                self.mixer(PlayerCommand::SetMuted { muted }, muted != self.muted, |r| r.muted = muted)
            }
            query => Reply { out: self.query(&query), ..Reply::default() },
        })
    }

    /// Plays a cast the screen remembered: a sender's SetURI and Play in one. The same URL rules apply, and
    /// request headers are dropped.
    pub fn replay(&mut self, mut media: MediaDescriptor) -> Result<Reply, UpnpError> {
        let Some(url) = web_url(&media.url).map(str::to_owned) else {
            return Err(UpnpError::InvalidArgs);
        };
        media.url = url;
        media.headers.clear();
        media.subtitles.retain(|subtitle| web_url(&subtitle.url).is_some());
        sanitize_artwork(&mut media);
        let mut reply = self.drive(Input::Sender(SenderCommand::SetUri(media)))?;
        self.metadata = None;
        let play = self.drive(Input::Sender(SenderCommand::Play))?;
        reply.commands.extend(play.commands);
        Ok(reply)
    }

    /// Feeds a player event (load finished, progress, ended...).
    /// A press on the receiver's own screen. Dropped (no change, no error)
    /// if the cast it was made on has been replaced.
    pub fn on_screen(&mut self, press: ScreenCommand) -> Result<Reply, UpnpError> {
        // The volume is the receiver's, not the cast's: it applies whatever is shown.
        match press.command {
            ScreenAction::SetVolume { volume } => {
                let volume = volume.min(100);
                Ok(self.mixer(PlayerCommand::SetVolume { volume }, volume != self.volume, |r| r.volume = volume))
            }
            ScreenAction::SetMuted { muted } => {
                Ok(self.mixer(PlayerCommand::SetMuted { muted }, muted != self.muted, |r| r.muted = muted))
            }
            _ => self.drive(Input::Screen(press)),
        }
    }

    pub fn on_player(&mut self, event: PlayerEvent) -> Reply {
        self.drive(Input::Player(event)).unwrap_or_default()
    }

    pub fn retry_route(&mut self, permit: crate::routing::RouteRetry) -> Reply {
        Self::transport_reply(self.session.retry_route(permit))
    }

    fn drive(&mut self, input: Input) -> Result<Reply, UpnpError> {
        self.session.handle(input).map(Self::transport_reply)
    }

    fn transport_reply(outcome: crate::Outcome) -> Reply {
        Reply {
            out: vec![],
            commands: outcome.commands,
            notify: if outcome.changed { vec![Service::AvTransport] } else { vec![] },
        }
    }

    fn mixer(&mut self, cmd: PlayerCommand, changed: bool, apply: impl FnOnce(&mut Self)) -> Reply {
        apply(self);
        Reply {
            out: vec![],
            commands: vec![cmd],
            notify: if changed { vec![Service::RenderingControl] } else { vec![] },
        }
    }

    /// The current track as UPnP strings, shared by queries and events.
    fn track(&self) -> Track {
        let cast = self.session.cast();
        let hms = |d: Option<std::time::Duration>| d.map_or_else(|| "0:00:00".to_string(), format_hms);
        Track {
            uri: cast.map(|c| c.media.url.clone()).unwrap_or_default(),
            duration: hms(cast.and_then(|c| c.duration)),
            position: hms(cast.map(|c| c.position)),
            count: if cast.is_some() { "1" } else { "0" },
        }
    }

    fn query(&self, action: &Action) -> Vec<(&'static str, String)> {
        use Action as A;
        let s = &self.session;
        let Track { uri, duration, position, count } = self.track();
        let cast = s.cast();
        let didl = match &self.metadata {
            Some((for_uri, didl)) if !uri.is_empty() && *for_uri == uri => didl.as_str(),
            _ => "",
        };
        // The speed the screen set, as UPnP writes it ("1", "3/2").
        let speed = upnp_speed(cast.map_or(1.0, |c| c.rate));
        let o = |pairs: &[(&'static str, &str)]| pairs.iter().map(|(k, v)| (*k, v.to_string())).collect();
        match action {
            A::GetTransportInfo => o(&[
                ("CurrentTransportState", s.transport_state().as_str()),
                ("CurrentTransportStatus", s.transport_status()),
                ("CurrentSpeed", &speed),
            ]),
            A::GetPositionInfo => o(&[
                ("Track", count),
                ("TrackDuration", &duration),
                ("TrackMetaData", didl),
                ("TrackURI", &uri),
                ("RelTime", &position),
                ("AbsTime", &position),
                ("RelCount", "2147483647"),
                ("AbsCount", "2147483647"),
            ]),
            A::GetMediaInfo => o(&[
                ("NrTracks", count),
                ("MediaDuration", &duration),
                ("CurrentURI", &uri),
                ("CurrentURIMetaData", didl),
                ("NextURI", ""),
                ("NextURIMetaData", ""),
                ("PlayMedium", "NETWORK"),
                ("RecordMedium", "NOT_IMPLEMENTED"),
                ("WriteStatus", "NOT_IMPLEMENTED"),
            ]),
            A::GetTransportSettings => o(&[("PlayMode", "NORMAL"), ("RecQualityMode", "NOT_IMPLEMENTED")]),
            A::GetCurrentTransportActions => o(&[("Actions", &self.available_actions())]),
            A::GetDeviceCapabilities => {
                o(&[("PlayMedia", "NETWORK"), ("RecMedia", "NOT_IMPLEMENTED"), ("RecQualityModes", "NOT_IMPLEMENTED")])
            }
            A::GetVolume => o(&[("CurrentVolume", &self.volume.to_string())]),
            A::GetMute => o(&[("CurrentMute", if self.muted { "1" } else { "0" })]),
            A::GetProtocolInfo => o(&[("Source", ""), ("Sink", &sink_protocol_info())]),
            A::GetCurrentConnectionIds => o(&[("ConnectionIDs", "0")]),
            A::GetCurrentConnectionInfo => o(&[
                ("RcsID", "0"),
                ("AVTransportID", "0"),
                ("ProtocolInfo", ""),
                ("PeerConnectionManager", ""),
                ("PeerConnectionID", "-1"),
                ("Direction", "Input"),
                ("Status", "OK"),
            ]),
            _ => vec![],
        }
    }

    /// The transport actions that would succeed now, derived from the phase.
    fn available_actions(&self) -> String {
        let actions: &[&str] = match self.session.phase() {
            Phase::Idle => &[],
            Phase::Loading { .. } => &["Play", "Pause", "Stop", "Seek"],
            Phase::Loaded { playback: Playback::Playing, .. } => &["Pause", "Stop", "Seek"],
            Phase::Loaded { .. } => &["Play", "Stop", "Seek"],
            Phase::Unloaded { .. } => &["Play", "Stop"],
        };
        let can_seek = self.session.cast().is_none_or(|cast| cast.can_seek());
        actions.iter().filter(|action| can_seek || **action != "Seek").copied().collect::<Vec<_>>().join(",")
    }

    /// The LastChange event body for `service`, ready to put in a GENA NOTIFY.
    pub fn last_change(&self, service: Service) -> String {
        let vars: Vec<(&str, String)> = match service {
            Service::AvTransport => {
                let s = &self.session;
                let Track { uri, duration, .. } = self.track();
                vec![
                    ("TransportState", s.transport_state().as_str().into()),
                    ("TransportStatus", s.transport_status().into()),
                    ("CurrentTransportActions", self.available_actions()),
                    ("AVTransportURI", uri.clone()),
                    ("CurrentTrackURI", uri),
                    ("CurrentTrackDuration", duration),
                ]
            }
            Service::RenderingControl => {
                vec![("Volume", self.volume.to_string()), ("Mute", u8::from(self.muted).to_string())]
            }
            Service::ConnectionManager => vec![],
        };
        let ns = match service {
            Service::RenderingControl => "urn:schemas-upnp-org:metadata-1-0/RCS/",
            _ => "urn:schemas-upnp-org:metadata-1-0/AVT/",
        };
        let channel = if service == Service::RenderingControl { r#" channel="Master""# } else { "" };
        let body: String = vars.iter().map(|(k, v)| format!(r#"<{k}{channel} val="{}"/>"#, escape(v))).collect();
        let event = format!(r#"<Event xmlns="{ns}"><InstanceID val="0">{body}</InstanceID></Event>"#);
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?><e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><LastChange>{}</LastChange></e:property></e:propertyset>"#,
            escape(&event)
        )
    }
}

/// An `http://` or `https://` URL with a host: what a cast may point at.
/// A speed as UPnP writes it: a whole number or a fraction ("1/2", "3/2").
pub fn upnp_speed(rate: f64) -> String {
    for den in [1u32, 2, 4, 8] {
        let num = rate * f64::from(den);
        if (num - num.round()).abs() < 1e-9 {
            let num = num.round() as i64;
            return if den == 1 { num.to_string() } else { format!("{num}/{den}") };
        }
    }
    rate.to_string()
}

fn sanitize_artwork(media: &mut MediaDescriptor) {
    if media.artwork_url.as_deref().is_some_and(|url| web_url(url).is_none()) {
        media.artwork_url = None;
    }
}

/// The URL to cast, trimmed, if it's web media a phone may send: `http` or
/// `https` (any case) with a host that isn't this computer. Loopback in any
/// spelling a resolver takes (`localhost`, `127.1`, `2130706433`, `[::1]`,
/// `0.0.0.0`) is refused, so a phone can't point the player at services
/// listening only locally. (A public name that resolves to loopback isn't
/// caught: that needs a lookup.)
///
/// Players read a URL two ways: browsers and WebViews by the WHATWG URL
/// standard (which drops tabs and newlines, reads `\` as `/`, decodes `%XX`
/// and maps full-width characters in the host), FFmpeg-based players by
/// splitting at the last `@` before the first `/`. The host is checked both
/// ways, and control characters (tabs and newlines among them) and `\` are refused outright, so
/// no spelling is loopback to one player and remote to this check.
pub fn web_url(uri: &str) -> Option<&str> {
    let url = uri.trim();
    if url.chars().any(|c| c.is_control() || c == '\\') {
        return None;
    }
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || whatwg_host_is_this_computer(&parsed)? {
        return None;
    }
    let rest = ["https://", "http://"].iter().find_map(|scheme| {
        let n = scheme.len();
        (url.is_char_boundary(n.min(url.len())) && url.len() >= n && url[..n].eq_ignore_ascii_case(scheme))
            .then(|| &url[n..])
    })?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = match host_port.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => host_port.split(':').next().unwrap_or_default(),
    };
    (!host.is_empty() && !is_this_computer(host)).then_some(url)
}

/// The host as a browser reads it: `None` when there is none.
fn whatwg_host_is_this_computer(url: &url::Url) -> Option<bool> {
    use url::Host;
    Some(match url.host()? {
        Host::Domain(d) => is_this_computer(d),
        Host::Ipv4(ip) => ip.is_loopback() || ip.is_unspecified(),
        Host::Ipv6(ip) => {
            let ip = std::net::IpAddr::V6(ip).to_canonical();
            ip.is_loopback() || ip.is_unspecified()
        }
    })
}

fn is_this_computer(host: &str) -> bool {
    use std::net::IpAddr;
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    let ip = host.parse::<IpAddr>().ok().or_else(|| legacy_ipv4(&host).map(IpAddr::V4));
    ip.map(|ip| ip.to_canonical()).is_some_and(|ip| ip.is_loopback() || ip.is_unspecified())
}

/// IPv4 as `inet_aton` reads it, which resolvers (and so players) accept:
/// one to four parts, each decimal, `0x` hex or `0` octal (`127.1`, `0x7f.1`,
/// `2130706433`).
fn legacy_ipv4(host: &str) -> Option<std::net::Ipv4Addr> {
    let parts: Vec<u64> = host
        .split('.')
        .map(|p| {
            if let Some(hex) = p.strip_prefix("0x") {
                u64::from_str_radix(hex, 16).ok()
            } else if p.len() > 1 && p.starts_with('0') {
                u64::from_str_radix(&p[1..], 8).ok()
            } else {
                p.parse().ok()
            }
        })
        .collect::<Option<_>>()?;
    let (last, head) = parts.split_last()?;
    if parts.len() > 4 || head.iter().any(|&p| p > 255) || *last >= 1u64 << (8 * (5 - parts.len())) {
        return None;
    }
    let addr = head.iter().enumerate().fold(*last, |acc, (i, &p)| acc | (p << (8 * (3 - i))));
    Some(std::net::Ipv4Addr::from(addr as u32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Gen;
    use crate::soap::parse_request;

    #[test]
    fn replay_loads_and_plays_web_media_only() {
        use crate::descriptor::Subtitle;

        let mut renderer = Renderer::default();
        let mut media = MediaDescriptor::video("  https://media.example.com/a.mp4  ");
        media.headers.insert("Authorization".into(), "example".into());
        media.artwork_url = Some("file:///example.png".into());
        media.subtitles = ["file:///example.vtt", "https://media.example.com/subs.vtt"]
            .map(|url| Subtitle { url: url.into(), lang: None, label: None })
            .to_vec();
        let reply = renderer.replay(media).unwrap();
        let [PlayerCommand::Load { media, .. }, ..] = reply.commands.as_slice() else {
            panic!("replay should load the remembered media");
        };
        assert_eq!(media.url, "https://media.example.com/a.mp4");
        assert!(media.headers.is_empty());
        assert_eq!(media.artwork_url, None);
        assert_eq!(media.subtitles.len(), 1);
        assert_eq!(media.subtitles[0].url, "https://media.example.com/subs.vtt");
        let view = serde_json::to_value(renderer.session().view()).unwrap();
        assert_eq!(view["playWhenReady"], true, "a replay plays once loaded");
        assert!(renderer.replay(MediaDescriptor::video("file:///example.mp4")).is_err());
    }

    #[test]
    fn loaded_view_publishes_the_descriptor_for_playback_history() {
        use crate::descriptor::{Delivery, Subtitle};
        use std::time::Duration;

        let mut renderer = Renderer::default();
        let mut media = MediaDescriptor::video("https://media.example.com/episode.mp4");
        media.title = Some("Example episode".into());
        media.mime = Some("video/mp4".into());
        media.artwork_url = Some("https://media.example.com/poster.jpg".into());
        media.duration = Some(Duration::from_secs(120));
        media.subtitles = vec![Subtitle {
            url: "https://media.example.com/episode.en.vtt".into(),
            lang: Some("en".into()),
            label: Some("English".into()),
        }];
        media.delivery = Delivery::OnDemand { start_at_secs: Some(10.0) };

        renderer.replay(media.clone()).unwrap();
        renderer.on_player(PlayerEvent::Loaded { gen: Gen(1), duration: Some(Duration::from_secs(125)) });
        let view = serde_json::to_value(renderer.view()).unwrap();
        assert_eq!(view["phase"], "loaded");
        assert_eq!(view["playback"], "playing");
        assert_eq!(view["title"], "Example episode");
        assert_eq!(view["durationSecs"], 125.0);
        assert_eq!(view["media"], serde_json::to_value(media).unwrap());
    }

    fn call(service: Service, body: &str) -> Action {
        let xml = format!(
            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>{body}</s:Body></s:Envelope>"#
        );
        Action::parse(service, &parse_request(&xml).unwrap()).unwrap()
    }

    #[test]
    fn only_web_urls_can_be_cast() {
        let mut r = Renderer::new();
        for bad in [
            "",
            "file:///etc/passwd",
            "--log-file=/tmp/x",
            "javascript:alert(1)",
            "http:///nohost",
            "smb://192.0.2.1/x",
            "http://localhost:8080/admin",
            "http://LOCALHOST./x",
            "http://api.localhost/x",
            "http://127.0.0.1:49494/desc.xml",
            "http://127.1/x",
            "http://2130706433/x",
            "http://0x7f.1/x",
            "http://0.0.0.0/x",
            "http://[::1]:8080/x",
            "http://[::ffff:127.0.0.1]/x",
            "http://user@127.0.0.1/x",
            // Loopback to a browser or WebView player (WHATWG URL), remote to a naive split.
            "http://127.0.0.1\\@cdn.example.com/x",
            "http://loc\talhost:8080/x",
            "http://127.0.0.1\n.example/x",
            "http://%6c%6fcalhost/x",
            "http://%31%32%37.0.0.1/x",
            "http://\u{ff11}\u{ff12}\u{ff17}.0.0.1/x",
            "http://\u{ff4c}\u{ff4f}\u{ff43}\u{ff41}\u{ff4c}\u{ff48}\u{ff4f}\u{ff53}\u{ff54}/x",
            "http://127.0.0.1\u{3002}/x",
            "http://127.0.0.1%2e/x",
            "http://loc alhost/x",
            "http://[0:0:0:0:0:0:0:1]/x",
            "http://[::ffff:7f00:1]/x",
            // Remote to a browser, loopback to FFmpeg's split at the last `@`.
            "http://cdn.example.com\\@127.0.0.1/x",
        ] {
            let e = r.act(Action::SetUri { uri: bad.into(), metadata: String::new() });
            assert!(matches!(e, Err(UpnpError::InvalidArgs)), "{bad} was accepted");
        }
        for good in [
            "HTTPS://cdn.example.com/a.m3u8",
            "http://192.0.2.10:8080/a.mp4",
            "http://[2001:db8::1]/a.mp4",
            "http://例.example/a.mp4",
            "http://cafe.example/a.mp4",
            // Spaces in a path or query are common in file names, CJK ones included.
            "http://cdn.example.com/My Video.mp4",
            "http://cdn.example.com/\u{7b2c}\u{3000}1\u{96c6}.mp4?title=Episode 1",
        ] {
            assert!(r.act(Action::SetUri { uri: good.into(), metadata: String::new() }).is_ok(), "{good} was refused");
        }
        // Spaces around the URL are trimmed, and the player gets the trimmed one.
        let reply = r.act(Action::SetUri { uri: "  http://media.example.com/a.mp4\n".into(), metadata: String::new() });
        match &reply.unwrap().commands[..] {
            [PlayerCommand::Load { media, .. }, ..] => assert_eq!(media.url, "http://media.example.com/a.mp4"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_replay_keeps_the_senders_metadata() {
        let mut r = Renderer::new();
        let didl = "<DIDL-Lite><item><dc:title>Episode 1</dc:title></item></DIDL-Lite>";
        r.act(Action::SetUri { uri: "http://media.example.com/e1.mp4".into(), metadata: didl.into() }).unwrap();
        r.act(Action::Play).unwrap();
        r.on_player(PlayerEvent::LoadFailed {
            gen: Gen(1),
            error: crate::errors::CastError::new(crate::errors::ErrorCode::Network),
        });
        // The phone presses Play again: a new load of the same media.
        r.act(Action::Play).unwrap();
        let media = r.act(Action::GetMediaInfo).unwrap().out;
        assert!(media.iter().any(|(k, v)| *k == "CurrentURIMetaData" && v == didl), "{media:?}");
    }

    #[test]
    fn the_described_speeds_are_the_ones_reported() {
        let scpd = Service::AvTransport.scpd();
        for rate in crate::keys::SPEEDS {
            let shown = upnp_speed(rate);
            assert!(scpd.contains(&format!("<allowedValue>{shown}</allowedValue>")), "{shown} isn't in the SCPD");
        }
        assert_eq!(upnp_speed(1.0), "1");
        assert_eq!(upnp_speed(0.75), "3/4");
    }

    #[test]
    fn senders_see_the_speed_and_the_metadata_of_the_current_cast() {
        let mut r = Renderer::new();
        let didl = "<DIDL-Lite><item><dc:title>Episode 1</dc:title></item></DIDL-Lite>";
        r.act(Action::SetUri { uri: "http://media.example.com/e1.mp4".into(), metadata: didl.into() }).unwrap();
        r.act(Action::Play).unwrap();
        r.on_player(PlayerEvent::Loaded { gen: Gen(1), duration: None });
        r.on_screen(ScreenCommand { gen: Gen(1), command: ScreenAction::SetRate { rate: 1.5 } }).unwrap();
        let info = r.act(Action::GetTransportInfo).unwrap().out;
        assert!(info.iter().any(|(k, v)| *k == "CurrentSpeed" && v == "3/2"), "{info:?}");
        let media = r.act(Action::GetMediaInfo).unwrap().out;
        assert!(media.iter().any(|(k, v)| *k == "CurrentURIMetaData" && v == didl));
        // Closed on the screen: back to idle, and the cast's metadata goes with it.
        r.on_screen(ScreenCommand { gen: Gen(1), command: ScreenAction::Close }).unwrap();
        let media = r.act(Action::GetMediaInfo).unwrap().out;
        assert!(media.iter().any(|(k, v)| *k == "CurrentURIMetaData" && v.is_empty()), "{media:?}");
    }

    #[test]
    fn a_full_cast() {
        let mut r = Renderer::new();
        let set = call(Service::AvTransport, "<u:SetAVTransportURI><InstanceID>0</InstanceID><CurrentURI>https://media.example.com/a.mp4</CurrentURI><CurrentURIMetaData></CurrentURIMetaData></u:SetAVTransportURI>");
        let reply = r.act(set).unwrap();
        assert!(matches!(reply.commands[0], PlayerCommand::Load { gen: Gen(1), .. }));
        assert_eq!(reply.notify, vec![Service::AvTransport]);
        r.act(Action::Play).unwrap();
        let reply = r.on_player(PlayerEvent::Loaded { gen: Gen(1), duration: Some(Duration::from_secs(90)) });
        assert_eq!(reply.commands, vec![PlayerCommand::Play]);
        let info = r.act(Action::GetTransportInfo).unwrap().out;
        assert_eq!(info[0], ("CurrentTransportState", "PLAYING".to_string()));
        let pos = r.act(Action::GetPositionInfo).unwrap().out;
        assert_eq!(pos[1], ("TrackDuration", "0:01:30".to_string()));
        assert!(r.last_change(Service::AvTransport).contains("TransportState val=&quot;PLAYING&quot;"));
    }

    #[test]
    fn a_sequential_stream_keeps_elapsed_time_but_cannot_seek() {
        let mut r = Renderer::new();
        r.act(Action::SetUri { uri: "http://media.example.com/stream.ts".into(), metadata: String::new() }).unwrap();
        r.act(Action::Play).unwrap();
        let gen = Gen(1);
        let seconds = Duration::from_secs;
        r.on_player(PlayerEvent::Loaded { gen, duration: Some(seconds(30)) });
        r.on_player(PlayerEvent::Seekability { gen, seekable: false });
        r.on_player(PlayerEvent::Progress { gen, position: seconds(20), duration: Some(seconds(80)) });
        let view = serde_json::to_value(r.view()).unwrap();
        assert_eq!(view["positionSecs"], 20.0);
        assert_eq!(view["unseekable"], true);
        assert!(view.get("durationSecs").is_none());
        assert!(!r.available_actions().contains("Seek"));
        assert_eq!(r.act(Action::Seek(seconds(10))).unwrap_err(), UpnpError::SeekModeNotSupported);

        r.on_player(PlayerEvent::Seekability { gen, seekable: true });
        r.on_player(PlayerEvent::Progress { gen, position: seconds(21), duration: Some(seconds(80)) });
        assert_eq!(r.act(Action::Seek(seconds(10))).unwrap().commands, [PlayerCommand::Seek { to: seconds(10) }]);

        r.on_player(PlayerEvent::Seekability { gen, seekable: false });
        r.on_player(PlayerEvent::Progress { gen, position: seconds(21), duration: Some(seconds(80)) });
        let ranges = vec![
            crate::BufferedRange { start: seconds(10), end: seconds(30) },
            crate::BufferedRange { start: seconds(40), end: seconds(50) },
        ];
        r.on_player(PlayerEvent::BufferedSeekRanges { gen, ranges });
        let view = serde_json::to_value(r.view()).unwrap();
        assert_eq!(view["bufferedSeekRanges"][0], serde_json::json!({"startSecs":10.0,"endSecs":30.0}));
        assert!(view.get("durationSecs").is_none());
        assert!(!r.available_actions().contains("Seek"));
        let seek = |gen, from, to| ScreenCommand {
            gen,
            command: ScreenAction::SeekBuffered { from: seconds(from), to: seconds(to) },
        };
        r.act(Action::Pause).unwrap();
        assert!(r.on_screen(seek(gen, 21, 45)).unwrap().commands.is_empty());
        assert_eq!(
            r.on_screen(seek(gen, 21, 23)).unwrap().commands,
            [PlayerCommand::SeekBuffered { id: 1, from: seconds(21), to: seconds(23) }]
        );
        let view = serde_json::to_value(r.view()).unwrap();
        assert_eq!(view["positionSecs"], 21.0);
        assert_eq!(view["bufferedSeekPending"], true);
        assert!(r.on_screen(seek(gen, 21, 23)).unwrap().commands.is_empty());
        r.on_player(PlayerEvent::BufferedSeekFinished { gen, id: 1, position: Some(seconds(23)) });
        assert_eq!(serde_json::to_value(r.view()).unwrap()["positionSecs"], 23.0);
        assert!(r.on_screen(seek(gen, 21, 23)).unwrap().commands.is_empty());
        assert_eq!(
            r.on_screen(seek(gen, 23, 21)).unwrap().commands,
            [PlayerCommand::SeekBuffered { id: 2, from: seconds(23), to: seconds(21) }]
        );
        // A completion of an earlier, abandoned seek neither frees nor moves the current one.
        r.on_player(PlayerEvent::BufferedSeekFinished { gen, id: 1, position: Some(seconds(40)) });
        let view = serde_json::to_value(r.view()).unwrap();
        assert_eq!((view["positionSecs"].clone(), view["bufferedSeekPending"].clone()), (23.0.into(), true.into()));
        r.on_player(PlayerEvent::BufferedSeekFinished { gen, id: 2, position: None });
        let view = serde_json::to_value(r.view()).unwrap();
        assert_eq!(view["positionSecs"], 23.0);
        assert!(view.get("bufferedSeekPending").is_none());
        assert_eq!(r.act(Action::Seek(seconds(25))).unwrap_err(), UpnpError::SeekModeNotSupported);
        assert!(r.on_screen(seek(Gen(2), 23, 25)).unwrap().commands.is_empty());
        r.on_player(PlayerEvent::BufferedSeekRanges { gen, ranges: vec![] });
        assert!(r.on_screen(seek(gen, 23, 25)).unwrap().commands.is_empty());
    }

    #[test]
    fn live_buffered_seeks_remain_local_and_reject_evicted_targets() {
        let mut r = Renderer::new();
        let metadata =
            "<DIDL-Lite><item><upnp:class>object.item.videoItem.videoBroadcast</upnp:class></item></DIDL-Lite>";
        let source = Action::SetUri { uri: "http://media.example.com/live.ts".into(), metadata: metadata.into() };
        r.act(source.clone()).unwrap();
        r.act(Action::Play).unwrap();
        let gen = Gen(1);
        let seconds = Duration::from_secs;
        let ranges = |gen, start, end| PlayerEvent::BufferedSeekRanges {
            gen,
            ranges: vec![crate::BufferedRange { start: seconds(start), end: seconds(end) }],
        };
        let seek = |gen, from, to| ScreenCommand {
            gen,
            command: ScreenAction::SeekBuffered { from: seconds(from), to: seconds(to) },
        };
        let finish = |gen, id, at| PlayerEvent::BufferedSeekFinished { gen, id, position: Some(seconds(at)) };
        r.on_player(PlayerEvent::Loaded { gen, duration: Some(seconds(60)) });
        r.on_player(PlayerEvent::Progress { gen, position: seconds(28), duration: Some(seconds(60)) });
        r.on_player(ranges(gen, 10, 30));
        // Even a platform-reported full seek does not grant it for a DLNA broadcast.
        r.on_player(PlayerEvent::Seekability { gen, seekable: true });
        let view = serde_json::to_value(r.view()).unwrap();
        assert_eq!(view["bufferedSeekRanges"], serde_json::json!([{"startSecs":10.0,"endSecs":30.0}]));
        assert!(view.get("durationSecs").is_none());
        assert!(!r.available_actions().contains("Seek"));
        assert_eq!(r.act(Action::Seek(seconds(20))).unwrap_err(), UpnpError::SeekModeNotSupported);

        assert_eq!(
            r.on_screen(seek(gen, 28, 20)).unwrap().commands,
            [PlayerCommand::SeekBuffered { id: 1, from: seconds(28), to: seconds(20) }]
        );
        r.on_player(ranges(gen, 25, 35));
        assert!(r.on_screen(seek(gen, 28, 35)).unwrap().commands.is_empty());
        r.on_player(finish(gen, 1, 25));
        let view = serde_json::to_value(r.view()).unwrap();
        assert_eq!(view["positionSecs"], 28.0);
        assert!(view.get("bufferedSeekPending").is_none());
        assert!(r.on_screen(seek(gen, 28, 20)).unwrap().commands.is_empty());

        assert_eq!(
            r.on_screen(seek(gen, 28, 35)).unwrap().commands,
            [PlayerCommand::SeekBuffered { id: 2, from: seconds(28), to: seconds(35) }]
        );
        r.on_player(finish(gen, 2, 35));
        assert_eq!(serde_json::to_value(r.view()).unwrap()["positionSecs"], 35.0);
        assert_eq!(
            r.on_screen(seek(gen, 35, 30)).unwrap().commands,
            [PlayerCommand::SeekBuffered { id: 3, from: seconds(35), to: seconds(30) }]
        );
        // Both endpoints are still retained, but a new gap separates them.
        r.on_player(PlayerEvent::BufferedSeekRanges {
            gen,
            ranges: vec![
                crate::BufferedRange { start: seconds(25), end: seconds(31) },
                crate::BufferedRange { start: seconds(33), end: seconds(38) },
            ],
        });
        r.on_player(finish(gen, 3, 30));
        assert_eq!(serde_json::to_value(r.view()).unwrap()["positionSecs"], 35.0);
        assert!(r.on_screen(seek(gen, 35, 30)).unwrap().commands.is_empty());
        assert_eq!(
            r.on_screen(seek(gen, 35, 38)).unwrap().commands,
            [PlayerCommand::SeekBuffered { id: 4, from: seconds(35), to: seconds(38) }]
        );
        r.act(Action::Stop).unwrap();
        assert_eq!(r.act(Action::Play).unwrap().commands, [PlayerCommand::Play]);
        r.on_player(finish(gen, 4, 38));
        assert_eq!(serde_json::to_value(r.view()).unwrap()["positionSecs"], 0.0);

        r.act(source).unwrap();
        r.act(Action::Play).unwrap();
        r.on_player(PlayerEvent::Loaded { gen: Gen(2), duration: None });
        r.on_player(ranges(gen, 25, 35));
        r.on_player(finish(gen, 2, 35));
        let view = serde_json::to_value(r.view()).unwrap();
        assert_eq!(view["positionSecs"], 0.0);
        assert!(view.get("bufferedSeekRanges").is_none());
    }

    #[test]
    fn losing_seek_notifies_subscribers_and_a_closed_player_restarts_at_zero() {
        let mut r = Renderer::new();
        r.act(Action::SetUri { uri: "http://media.example.com/stream.ts".into(), metadata: String::new() }).unwrap();
        r.act(Action::Play).unwrap();
        let gen = Gen(1);
        let seconds = Duration::from_secs;
        // mpv reports it after file-loaded; it can also arrive while the cast still loads.
        assert!(r.on_player(PlayerEvent::Seekability { gen, seekable: false }).notify.contains(&Service::AvTransport));
        assert!(!r.last_change(Service::AvTransport).contains("Seek"));
        r.on_player(PlayerEvent::Loaded { gen, duration: Some(seconds(30)) });
        let view = serde_json::to_value(r.view()).unwrap();
        assert_eq!(view["unseekable"], true);
        assert!(view.get("durationSecs").is_none());
        assert!(r.on_player(PlayerEvent::Seekability { gen, seekable: true }).notify.contains(&Service::AvTransport));
        assert!(r.available_actions().contains("Seek"));

        r.on_player(PlayerEvent::Seekability { gen, seekable: false });
        r.on_player(PlayerEvent::Progress { gen, position: seconds(20), duration: None });
        r.on_player(PlayerEvent::Closed { gen });
        r.act(Action::Play).unwrap();
        let reload = r.on_player(PlayerEvent::Loaded { gen: Gen(2), duration: Some(seconds(30)) });
        assert!(!reload.commands.iter().any(|c| matches!(c, PlayerCommand::Seek { .. })));
    }

    #[test]
    fn typed_parsing_rejects_bad_calls() {
        let bad = |svc, body: &str| {
            let xml = format!("<Envelope><Body>{body}</Body></Envelope>");
            Action::parse(svc, &parse_request(&xml).unwrap()).unwrap_err()
        };
        assert_eq!(
            bad(Service::AvTransport, "<Seek><InstanceID>0</InstanceID><Unit>TRACK_NR</Unit><Target>2</Target></Seek>"),
            UpnpError::SeekModeNotSupported
        );
        assert_eq!(bad(Service::AvTransport, "<Play><InstanceID>3</InstanceID></Play>"), UpnpError::InvalidInstanceId);
        assert_eq!(bad(Service::AvTransport, "<Record><InstanceID>0</InstanceID></Record>"), UpnpError::InvalidAction);
        assert_eq!(
            bad(
                Service::RenderingControl,
                "<SetMute><InstanceID>0</InstanceID><DesiredMute>maybe</DesiredMute></SetMute>"
            ),
            UpnpError::InvalidArgs
        );
        assert_eq!(
            call(Service::AvTransport, "<Seek><Unit>REL_TIME</Unit><Target>0:00:30</Target></Seek>"),
            Action::Seek(Duration::from_secs(30))
        );
    }

    /// The service table (what senders are told) and `Action` (what is
    /// parsed and logged) must name the same actions.
    #[test]
    fn every_advertised_action_parses_to_itself() {
        use crate::service::{ActionSpec, ArgSpec, Dir};
        let value = |arg: &str| match arg {
            "CurrentURI" => "https://media.example.com/a.mp4",
            "Unit" => "REL_TIME",
            "Target" => "0:00:01",
            "DesiredMute" => "1",
            "Speed" => "1",
            _ => "0",
        };
        let mut count = 0;
        for service in Service::ALL {
            for ActionSpec(name, args) in service.actions() {
                let call = crate::soap::RawCall {
                    action: name.to_string(),
                    args: args
                        .iter()
                        .filter(|ArgSpec(_, dir, _)| *dir == Dir::In)
                        .map(|ArgSpec(a, _, _)| (a.to_string(), value(a).to_string()))
                        .collect(),
                };
                let action = Action::parse(service, &call).unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!(action.name(), *name);
                count += 1;
            }
        }
        assert_eq!(count, 18, "every Action variant is advertised exactly once");
    }

    #[test]
    fn the_screen_sets_the_receivers_volume() {
        let mut r = Renderer::new();
        let press = |command| ScreenCommand { gen: crate::session::Gen(1), command };
        let reply = r.on_screen(press(ScreenAction::SetVolume { volume: 120 })).unwrap();
        assert_eq!(reply.commands, vec![PlayerCommand::SetVolume { volume: 100 }]);
        assert_eq!(reply.notify, vec![Service::RenderingControl], "phones see the new volume");
        r.on_screen(press(ScreenAction::SetMuted { muted: true })).unwrap();
        let view = serde_json::to_value(r.view()).unwrap();
        assert_eq!((view["volume"].as_u64(), view["muted"].as_bool()), (Some(100), Some(true)));
    }

    #[test]
    fn volume_events_only_when_changed() {
        let mut r = Renderer::new();
        assert_eq!(r.act(Action::SetVolume(70)).unwrap().notify, vec![Service::RenderingControl]);
        assert!(r.act(Action::SetVolume(70)).unwrap().notify.is_empty());
        assert_eq!(r.act(Action::GetVolume).unwrap().out, vec![("CurrentVolume", "70".to_string())]);
    }
}
