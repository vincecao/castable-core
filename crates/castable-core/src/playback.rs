//! Playback types and media admission shared by sender protocols.

use crate::{CastError, MediaDescriptor, TransportState};
use std::{sync::Arc, time::Duration};

/// Identity for one connected sender. A new connection gets a fresh identity.
/// Cloning this marker preserves identity even when playback loads a new generation.
#[derive(Debug, Clone, Default)]
pub struct SenderId(Arc<()>);

impl PartialEq for SenderId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for SenderId {}

/// The ownership identity a sender command speaks as. `Anonymous` is the
/// shared owner every sender without a connection identity uses: DLNA
/// controllers, which have no stable identity, and local history replays,
/// which aren't protocol senders at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SenderOwner {
    Anonymous,
    Identified(SenderId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PlaybackError {
    #[error("invalid playback arguments")]
    InvalidArgs,
    #[error("playback transition unavailable")]
    TransitionNotAvailable,
    #[error("seeking is unavailable for this media")]
    SeekUnavailable,
    #[error("seek target is outside the playback timeline")]
    SeekOutOfRange,
    #[error("sender does not own the current cast")]
    NotOwner,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportControl {
    Play,
    Pause,
    Stop,
    Seek,
}

/// Snapshot of the shared player. Controls describe the current media and
/// player state. The receiver separately checks who can issue those commands.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackStatus {
    pub state: TransportState,
    pub media: Option<MediaDescriptor>,
    pub position: Duration,
    pub duration: Option<Duration>,
    pub rate: f64,
    pub controls: Vec<TransportControl>,
    pub error: Option<CastError>,
}

/// Validates media a sender asks to load, in place: the main URL must be a web
/// URL and is canonicalized to its accepted spelling, only the headers
/// [`admitted_header`] names are kept, and nested URLs (subtitles, artwork, posters) are canonicalized the
/// same way or dropped when invalid.
pub(crate) fn admit_media(media: &mut MediaDescriptor) -> Result<(), PlaybackError> {
    media.url = web_url(&media.url).ok_or(PlaybackError::InvalidArgs)?.to_owned();
    media.headers = std::mem::take(&mut media.headers)
        .into_iter()
        .filter_map(|(name, value)| admitted_header(&name, &value).map(|name| (name.to_owned(), value)))
        .collect();
    media.subtitles.retain_mut(|subtitle| match web_url(&subtitle.url).map(str::to_owned) {
        Some(url) => {
            subtitle.url = url;
            true
        }
        None => false,
    });
    media.artwork_url = media.artwork_url.take().and_then(|url| web_url(&url).map(str::to_owned));
    media.poster_url = media.poster_url.take().and_then(|url| web_url(&url).map(str::to_owned));
    Ok(())
}

/// The canonical name of a request header a sender may set, or `None` when the
/// header is refused. Some servers only answer a known `Referer` or
/// `User-Agent`; anything else (cookies and credentials among them) never
/// reaches a player. A value must be printable ASCII, so it can't break out of
/// its header line.
pub fn admitted_header(name: &str, value: &str) -> Option<&'static str> {
    let printable = !value.trim().is_empty() && value.bytes().all(|byte| (b' '..=b'~').contains(&byte));
    ["Referer", "User-Agent"].into_iter().find(|admitted| printable && name.eq_ignore_ascii_case(admitted))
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

    #[test]
    fn admission_keeps_only_safe_referer_and_user_agent_headers() {
        let mut media = MediaDescriptor::video("https://media.example.com/video.mp4");
        media.headers = [
            ("referer", "https://media.example.com/"),
            ("USER-AGENT", "Sample/1.0"),
            ("Cookie", "example"),
            ("Authorization", "example"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .into();
        assert_eq!(admit_media(&mut media), Ok(()));
        let kept: Vec<_> = media.headers.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect();
        assert_eq!(kept, [("Referer", "https://media.example.com/"), ("User-Agent", "Sample/1.0")]);

        for unsafe_value in ["", "  ", "a\r\nCookie: example", "a\0", "caf\u{e9}"] {
            assert_eq!(admitted_header("Referer", unsafe_value), None, "{unsafe_value:?}");
        }
    }

    #[test]
    fn admission_validates_and_trims_poster_urls() {
        let mut media = MediaDescriptor::video("https://media.example.com/video.mp4");
        for invalid in ["file:///poster.png", "http://127.0.0.1/poster.png", "http://localhost/poster.png"] {
            media.poster_url = Some(invalid.into());
            assert_eq!(admit_media(&mut media), Ok(()));
            assert_eq!(media.poster_url, None, "{invalid}");
        }

        media.poster_url = Some("  https://cdn.example.com/poster.png  ".into());
        assert_eq!(admit_media(&mut media), Ok(()));
        assert_eq!(media.poster_url.as_deref(), Some("https://cdn.example.com/poster.png"));
    }
}
