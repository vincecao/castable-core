//! The media descriptor: the one type every product shares.
//! Sources produce it, the cast library sends it, the receiver plays it.
//! Mirrored in TypeScript by `packages/protocol`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

/// What kind of media a descriptor points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Video,
    Audio,
    Image,
}

/// How the media is delivered. A discriminated union: a live stream has no
/// duration and can't be seeked; on-demand media may carry a start position.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Delivery {
    OnDemand {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_at_secs: Option<f64>,
    },
    Live,
}

impl Default for Delivery {
    fn default() -> Self {
        Delivery::OnDemand { start_at_secs: None }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subtitle {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaDescriptor {
    pub url: String,
    pub kind: MediaKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Artwork supplied by the sender, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
    /// A taller poster the sender named, when it has one over the artwork.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
    /// The series or show a sender names for an episode, when the title is the episode's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_title: Option<String>,
    /// The episode's own number in its series, when the sender says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_number: Option<u32>,
    /// The source duration declared by the sender, if it knows one. This is
    /// display metadata, not proof that the stream exposes that timeline.
    #[serde(default, rename = "durationSecs", with = "crate::time::opt_secs", skip_serializing_if = "Option::is_none")]
    pub duration: Option<Duration>,
    /// Extra request headers some streams need (Referer, User-Agent).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtitles: Vec<Subtitle>,
    #[serde(default)]
    pub delivery: Delivery,
}

impl MediaDescriptor {
    /// A plain on-demand video at `url`.
    pub fn video(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            kind: MediaKind::Video,
            mime: None,
            title: None,
            artwork_url: None,
            poster_url: None,
            series_title: None,
            episode_number: None,
            duration: None,
            headers: BTreeMap::new(),
            subtitles: Vec::new(),
            delivery: Delivery::default(),
        }
    }

    pub fn is_live(&self) -> bool {
        matches!(self.delivery, Delivery::Live)
    }

    /// Guess live-ness and kind from a MIME type or URL when the sender
    /// gives no metadata. HLS is treated as on-demand until the player
    /// reports otherwise.
    pub fn from_url_and_mime(url: impl Into<String>, mime: Option<String>) -> Self {
        let url = url.into();
        let kind = match mime_essence(mime.as_deref()).split_once('/') {
            Some(("audio", _)) => MediaKind::Audio,
            Some(("image", _)) => MediaKind::Image,
            _ => MediaKind::Video,
        };
        Self { kind, mime, ..Self::video(url) }
    }

    /// The server's host (and port, if not the default), for logs and status.
    pub fn host(&self) -> String {
        url::Url::parse(&self.url)
            .ok()
            .and_then(|u| {
                let host = u.host_str()?.to_owned();
                Some(u.port().map_or(host.clone(), |p| format!("{host}:{p}")))
            })
            .unwrap_or_default()
    }

    /// The delivery format, from the MIME type or the URL: "hls", "dash",
    /// "mp4", "webm", "matroska", "mpegts", "mp3"... `None` if unclear.
    /// MIME parameters (`video/mp2t; codecs=...`) do not alter the container.
    pub fn format(&self) -> Option<&'static str> {
        let mime = mime_essence(self.mime.as_deref());
        let ext = extension(&self.url);
        Some(match (mime.as_str(), ext.as_str()) {
            (m, _) if m.contains("mpegurl") => "hls",
            (_, "m3u8") => "hls",
            (m, _) if m.contains("dash") => "dash",
            (_, "mpd") => "dash",
            // Some senders advertise every video as MP4. Keep a transport stream
            // recognizable before the proxy replaces its filename with a token.
            ("video/mp4", "ts" | "m2ts" | "mts") => "mpegts",
            ("video/mp4" | "audio/mp4", _) | (_, "mp4" | "m4v" | "m4a" | "mov") => "mp4",
            ("video/webm" | "audio/webm", _) | (_, "webm") => "webm",
            ("video/x-matroska", _) | (_, "mkv") => "matroska",
            ("video/mp2t" | "video/vnd.dlna.mpeg-tts", _) | (_, "ts" | "m2ts" | "mts") => "mpegts",
            ("audio/mpeg", _) | (_, "mp3") => "mp3",
            ("audio/flac", _) | (_, "flac") => "flac",
            _ => return None,
        })
    }

    /// Whether the sender named video or audio a player could try, by format or
    /// by MIME type. False for images, documents and links that say nothing, a
    /// wildcard type (`video/*`) included.
    pub fn names_playable_media(&self) -> bool {
        let playable_mime = || matches!(mime_essence(self.mime.as_deref()).split_once('/'), Some(("video" | "audio", subtype)) if subtype != "*");
        self.kind != MediaKind::Image && (self.format().is_some() || playable_mime())
    }

    /// The canonical MIME type for a proxied stream format, when the proxy
    /// hides the sender's original suffix and the player still needs the same
    /// container label the direct URL carried. DASH has none: it is never proxied.
    pub fn canonical_format_mime(&self) -> Option<&'static str> {
        let audio = self.kind == MediaKind::Audio;
        Some(match self.format()? {
            "hls" => "application/vnd.apple.mpegurl",
            "mpegts" => "video/mp2t",
            "mp4" if audio => "audio/mp4",
            "mp4" => "video/mp4",
            "webm" if audio => "audio/webm",
            "webm" => "video/webm",
            "matroska" => "video/x-matroska",
            "mp3" => "audio/mpeg",
            "flac" => "audio/flac",
            _ => return None,
        })
    }

    /// What to call the media on screen: the sender's title, else the URL's
    /// file name decoded (`Sample%20Movie.mp4` → `Sample Movie`), else its host.
    /// The UIs (`titleOf` in TypeScript) follow the same rule.
    pub fn display_title(&self) -> String {
        if let Some(t) = self.title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            return t.to_owned();
        }
        let file = url::Url::parse(&self.url)
            .ok()
            .and_then(|u| u.path_segments()?.rev().find(|s| !s.is_empty()).map(str::to_owned))
            .map(|f| percent_encoding::percent_decode_str(&f).decode_utf8_lossy().into_owned())
            .unwrap_or_default();
        let stem = match file.rsplit_once('.') {
            Some((stem, ext))
                if !stem.is_empty()
                    && (2..=5).contains(&ext.len())
                    && ext.chars().all(|c| c.is_ascii_alphanumeric()) =>
            {
                stem
            }
            _ => file.as_str(),
        };
        if stem.is_empty() {
            self.host()
        } else {
            stem.to_owned()
        }
    }
}

/// A MIME type without its parameters, lower case: `Video/MP4; codecs=…` is
/// `video/mp4`. "" if there's none.
fn mime_essence(mime: Option<&str>) -> String {
    mime.and_then(|mime| mime.split(';').next()).unwrap_or_default().trim().to_ascii_lowercase()
}

/// A URL's file extension, lower case: the path's, or the query's end when a
/// script serves a stream (`.../m.php?data=…&x.m3u8`); "" if there's none.
pub fn extension(url: &str) -> String {
    let url = url.split('#').next().unwrap_or_default().to_ascii_lowercase();
    let ext = |s: &str| s.rsplit_once('.').map(|(_, e)| e.to_owned()).filter(|e| !e.contains(['/', '?', '=', '&']));
    let stream = ext(&url).filter(|e| e == "m3u8" || e == "mpd");
    stream.or_else(|| ext(url.split('?').next().unwrap_or_default())).unwrap_or_default()
}

#[cfg(test)]
mod title_tests {
    use super::{extension, MediaDescriptor};

    #[test]
    fn a_title_falls_back_to_the_decoded_file_name() {
        let t = |url: &str| MediaDescriptor::video(url).display_title();
        assert_eq!(t("https://media.example.com/movies/Sample%20Movie%20%28Cut%29.mp4?t=1"), "Sample Movie (Cut)");
        assert_eq!(t("https://media.example.com/a%20b/Episode%201.mkv"), "Episode 1");
        assert_eq!(t("https://media.example.com/live/index.m3u8"), "index");
        assert_eq!(t("http://192.0.2.10:8080/"), "192.0.2.10:8080");
        assert_eq!(t("https://media.example.com/100%"), "100%");
        let mut m = MediaDescriptor::video("https://media.example.com/a.mp4");
        m.title = Some("  Sample Movie ".into());
        assert_eq!(m.display_title(), "Sample Movie");
    }

    #[test]
    fn transport_stream_suffix_overrides_a_generic_mp4_video_label() {
        for suffix in ["ts", "M2TS", "mts"] {
            let url = format!("https://media.example.com/film.{suffix}?v=1");
            let media = MediaDescriptor::from_url_and_mime(url, Some("video/mp4; codecs=avc1".into()));
            assert_eq!(media.format(), Some("mpegts"));
            assert_eq!(media.canonical_format_mime(), Some("video/mp2t"));
        }
        let hls = MediaDescriptor::from_url_and_mime(
            "https://media.example.com/film.ts",
            Some("application/vnd.apple.mpegurl".into()),
        );
        assert_eq!(hls.format(), Some("hls"));
    }

    #[test]
    fn playable_media_is_named_by_format_or_mime() {
        let named = |url: &str, mime: Option<&str>| {
            MediaDescriptor::from_url_and_mime(url, mime.map(Into::into)).names_playable_media()
        };
        assert!(named("https://media.example.com/a.mkv", None));
        assert!(named("https://media.example.com/a", Some("Video/X-MSVideo")));
        assert!(named("https://media.example.com/a", Some("audio/ogg")));
        assert!(!named("https://media.example.com/a", None));
        assert!(!named("https://media.example.com/a", Some("video/*")));
        assert!(!named("https://media.example.com/a.mp4", Some("IMAGE/PNG")));
        assert!(!named("https://media.example.com/a.json", Some("application/json")));
        assert!(!named("https://media.example.com/a.png", Some("image/png")));
    }

    #[test]
    fn a_proxied_format_keeps_its_mime_type() {
        for (file, mime, canonical) in [
            ("a.m3u8", None, Some("application/vnd.apple.mpegurl")),
            ("a.ts", None, Some("video/mp2t")),
            ("a.mp4", None, Some("video/mp4")),
            ("a", Some("Audio/MP4"), Some("audio/mp4")),
            ("a.webm", None, Some("video/webm")),
            ("a", Some("audio/webm"), Some("audio/webm")),
            ("a.mkv", None, Some("video/x-matroska")),
            ("a.mp3", None, Some("audio/mpeg")),
            ("a.flac", None, Some("audio/flac")),
            ("a.mpd", None, None),
            ("a.ogv", Some("video/ogg"), None),
        ] {
            let media =
                MediaDescriptor::from_url_and_mime(format!("https://media.example.com/{file}"), mime.map(Into::into));
            assert_eq!(media.canonical_format_mime(), canonical, "{file} {mime:?}");
        }
    }

    #[test]
    fn host_and_format_for_logs() {
        let m = MediaDescriptor::video("https://user:pw@cdn.example.com:8443/hls/6b09e9cc87066.m3u8?sign=x");
        assert_eq!((m.host().as_str(), m.format()), ("cdn.example.com:8443", Some("hls")));
        let mut m = MediaDescriptor::video("https://media.example.com/play?id=1");
        assert_eq!(m.format(), None);
        // A script serving a playlist names it at the query's end.
        assert_eq!(MediaDescriptor::video("https://media.example.com/m.php?data=x&y.m3u8").format(), Some("hls"));
        assert_eq!(extension("https://media.example.com/a.mp4?t=1#x"), "mp4");
        m.mime = Some("video/mp4".into());
        assert_eq!(m.format(), Some("mp4"));
        assert_eq!(MediaDescriptor::video("https://media.example.com/a.mts").format(), Some("mpegts"));
        assert_eq!(
            MediaDescriptor::from_url_and_mime(
                "https://media.example.com/live",
                Some("video/mp2t; codecs=avc1".into())
            )
            .format(),
            Some("mpegts")
        );
        assert_eq!(
            MediaDescriptor::from_url_and_mime(
                "https://media.example.com/live",
                Some("video/vnd.dlna.mpeg-tts".into())
            )
            .format(),
            Some("mpegts")
        );
        assert_eq!(
            MediaDescriptor::video("https://media.example.com/a.mts").canonical_format_mime(),
            Some("video/mp2t")
        );
    }
}
