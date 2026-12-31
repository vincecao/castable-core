//! DIDL-Lite metadata that senders attach to `SetAVTransportURI`.
//! Parsed tolerantly: many senders send odd prefixes, missing namespaces or
//! nothing at all, and the cast must still work.

use crate::descriptor::{Delivery, MediaDescriptor, MediaKind};
use crate::time::parse_hms;

/// Longest sender-declared duration accepted (100 hours).
const MAX_DECLARED_DURATION: std::time::Duration = std::time::Duration::from_secs(100 * 3600);
use crate::xml::parse;

/// Builds the descriptor for a cast from its URI and optional DIDL-Lite.
pub fn descriptor_from(uri: &str, metadata: Option<&str>) -> MediaDescriptor {
    let mut media = MediaDescriptor::from_url_and_mime(uri, None);
    let root = metadata.filter(|m| !m.trim().is_empty()).and_then(parse);
    let Some(item) = root.as_ref().and_then(|root| root.find("item")) else {
        return guess_from_url(media);
    };
    let text = |name| item.child_text(name).map(str::trim).filter(|text| !text.is_empty());
    let title = text("title");
    let program_title = text("programTitle");
    let series_title = text("seriesTitle");
    // Some senders put the series name in dc:title and the episode in upnp:programTitle.
    let title = if title == series_title { program_title.or(title) } else { title.or(program_title) };
    media.title = title.map(str::to_owned);
    media.series_title = series_title.filter(|series| Some(*series) != title).map(str::to_owned);
    media.episode_number = text("episodeNumber").and_then(|n| n.parse().ok());
    let base = url::Url::parse(uri).ok();
    let image_url = |tag| {
        text(tag)
            .and_then(|value| url::Url::options().base_url(base.as_ref()).parse(value).ok())
            .filter(|url| url.username().is_empty() && url.password().is_none())
            .map(String::from)
    };
    media.artwork_url = image_url("albumArtURI");
    let distinct_poster = |tag| {
        image_url(tag)
            .filter(|poster| crate::playback::web_url(poster).is_some() && Some(poster) != media.artwork_url.as_ref())
    };
    media.poster_url = distinct_poster("posterURI").or_else(|| distinct_poster("poster"));
    // protocolInfo is "http-get:*:<mime>:<dlna flags>"
    let resources = || item.children.iter().filter(|c| c.name.eq_ignore_ascii_case("res"));
    let same_url = |text: &str| base.is_some() && url::Url::parse(text).ok() == base;
    let cast_resource =
        resources().find(|c| c.text.trim() == uri).or_else(|| resources().find(|c| same_url(c.text.trim())));
    let res = cast_resource.or_else(|| item.child("res"));
    if let Some(mime) = res.and_then(|r| r.attr("protocolInfo")).and_then(|p| p.split(':').nth(2)).filter(|m| *m != "*")
    {
        media.mime = Some(mime.to_string());
    }
    // The sender declares this: keep only a plausible length. Where no resource is the one cast,
    // the first may be a preview of it: believe a length only if none says otherwise.
    let declared =
        |r: &crate::xml::Element| r.attr("duration").and_then(parse_hms).filter(|d| *d <= MAX_DECLARED_DURATION);
    media.duration = match cast_resource {
        Some(resource) => declared(resource),
        None => {
            let mut lengths = resources().filter_map(declared);
            lengths.next().filter(|first| lengths.all(|length| length == *first))
        }
    };
    let class = item.child_text("class").unwrap_or_default();
    media.kind = if class.contains("audioItem") {
        MediaKind::Audio
    } else if class.contains("imageItem") {
        MediaKind::Image
    } else {
        kind_from_mime(media.mime.as_deref()).unwrap_or(MediaKind::Video)
    };
    if class.contains("videoBroadcast") || class.contains("audioBroadcast") {
        media.delivery = Delivery::Live;
    }
    guess_from_url(media)
}

fn kind_from_mime(mime: Option<&str>) -> Option<MediaKind> {
    let m = mime?;
    Some(if m.starts_with("audio/") {
        MediaKind::Audio
    } else if m.starts_with("image/") {
        MediaKind::Image
    } else {
        MediaKind::Video
    })
}

/// Fills a missing MIME type from the URL's extension. A URL that names a
/// stream (`.m3u8`, `.mpd`, the query's end too) wins over the sender's MIME
/// type: senders often say `video/mp4` for anything, and a player that reads
/// a playlist as a file fails.
fn guess_from_url(mut media: MediaDescriptor) -> MediaDescriptor {
    let ext = crate::descriptor::extension(&media.url);
    if media.mime.is_none() || matches!(ext.as_str(), "m3u8" | "mpd") {
        media.mime = match ext.as_str() {
            "m3u8" => Some("application/vnd.apple.mpegurl"),
            "mpd" => Some("application/dash+xml"),
            "mp4" | "m4v" => Some("video/mp4"),
            "mov" => Some("video/quicktime"),
            "mkv" => Some("video/x-matroska"),
            "mp3" => Some("audio/mpeg"),
            "m4a" => Some("audio/mp4"),
            "jpg" | "jpeg" => Some("image/jpeg"),
            "png" => Some("image/png"),
            _ => None,
        }
        .map(str::to_string)
        .or(media.mime);
        if let Some(kind) = kind_from_mime(media.mime.as_deref()) {
            media.kind = kind;
        }
    }
    media
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_title_mime_and_class() {
        let didl = r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/"><item id="0" parentID="-1" restricted="1"><dc:title>Episode 1</dc:title><upnp:class>object.item.videoItem</upnp:class><res protocolInfo="http-get:*:video/mp4:DLNA.ORG_OP=01" duration="0:01:30.500">https://media.example.com/e1.mp4</res></item></DIDL-Lite>"#;
        let m = descriptor_from("https://media.example.com/e1.mp4", Some(didl));
        assert_eq!(m.title.as_deref(), Some("Episode 1"));
        assert_eq!(m.mime.as_deref(), Some("video/mp4"));
        assert_eq!(m.kind, MediaKind::Video);
        assert_eq!(m.duration, Some(std::time::Duration::from_millis(90_500)));
    }

    #[test]
    fn keeps_the_item_title_unless_it_only_names_the_series() {
        let cases = [
            ("<dc:title>Special Cut</dc:title>", "Special Cut"),
            ("<dc:title>Example Series</dc:title>", "Episode 2"),
            ("<dc:title> </dc:title>", "Episode 2"),
        ];
        for (title, expected) in cases {
            let didl = format!(
                "<item>{title}<upnp:seriesTitle>Example Series</upnp:seriesTitle><upnp:programTitle>Episode 2</upnp:programTitle></item>"
            );
            let media = descriptor_from("https://media.example.com/e2.mp4", Some(&didl));
            assert_eq!(media.display_title(), expected);
        }
    }

    #[test]
    fn keeps_poster_artwork_and_episode_separate() {
        let uri = "https://media.example.com/e2.mp4";
        let metadata = "<item><title>Example Series</title><seriesTitle>Example Series</seriesTitle><programTitle>Episode 2</programTitle><episodeNumber>2</episodeNumber><albumArtURI>/still.webp</albumArtURI><posterURI>/poster.webp</posterURI></item>";
        let media = descriptor_from(uri, Some(metadata));
        assert_eq!(media.display_title(), "Episode 2");
        assert_eq!(media.series_title.as_deref(), Some("Example Series"));
        assert_eq!(media.episode_number, Some(2));
        assert_eq!(media.artwork_url.as_deref(), Some("https://media.example.com/still.webp"));
        assert_eq!(media.poster_url.as_deref(), Some("https://media.example.com/poster.webp"));
        for poster in ["https://media.example.com/still.webp", "https://user:password@media.example.com/poster.webp"] {
            let metadata = metadata.replace("/poster.webp", poster);
            assert_eq!(descriptor_from(uri, Some(&metadata)).poster_url, None);
        }
    }

    #[test]
    fn falls_back_to_a_distinct_poster_when_poster_uri_matches_artwork() {
        let uri = "https://media.example.com/e2.mp4";
        let metadata = "<item><albumArtURI>/still.webp</albumArtURI><posterURI>/still.webp</posterURI><poster>/poster.webp</poster></item>";
        let media = descriptor_from(uri, Some(metadata));
        assert_eq!(media.artwork_url.as_deref(), Some("https://media.example.com/still.webp"));
        assert_eq!(media.poster_url.as_deref(), Some("https://media.example.com/poster.webp"));

        let duplicate = metadata.replace("<poster>/poster.webp</poster>", "<poster>/still.webp</poster>");
        assert_eq!(descriptor_from(uri, Some(&duplicate)).poster_url, None);
    }

    #[test]
    fn falls_back_to_a_safe_poster_when_poster_uri_is_unsafe() {
        let uri = "https://media.example.com/e2.mp4";
        for poster_uri in ["file:///poster.webp", "http://127.0.0.1/poster.webp"] {
            let metadata = format!(
                "<item><posterURI>{poster_uri}</posterURI><poster>https://cdn.example.com/poster.webp</poster></item>"
            );
            let media = descriptor_from(uri, Some(&metadata));
            assert_eq!(media.poster_url.as_deref(), Some("https://cdn.example.com/poster.webp"), "{poster_uri}");
        }
    }

    #[test]
    fn survives_missing_or_broken_metadata() {
        let m = descriptor_from("https://media.example.com/live.m3u8?token=1", None);
        assert_eq!(m.mime.as_deref(), Some("application/vnd.apple.mpegurl"));
        // A script's playlist, which the sender calls video/mp4.
        let didl = r#"<DIDL-Lite><item><res protocolInfo="http-get:*:video/mp4:*">x</res></item></DIDL-Lite>"#;
        let m = descriptor_from("https://media.example.com/m.php?data=x&y.m3u8", Some(didl));
        assert_eq!(m.mime.as_deref(), Some("application/vnd.apple.mpegurl"));
        let m = descriptor_from("https://media.example.com/song.mp3", Some("<not xml"));
        assert_eq!(m.kind, MediaKind::Audio);
    }

    #[test]
    fn the_duration_is_the_cast_resources_own() {
        let secs = |s| Some(std::time::Duration::from_secs(s));
        let didl = r#"<DIDL-Lite><item><res duration="0:00:30">http://media.example.com/preview.mp4</res><res duration="0:25:00">http://media.example.com/e1.mp4</res></item></DIDL-Lite>"#;
        for uri in
            ["http://media.example.com/e1.mp4", "http://media.example.com:80/e1.mp4", "HTTP://MEDIA.example.com/e1.mp4"]
        {
            assert_eq!(descriptor_from(uri, Some(didl)).duration, secs(1500), "{uri}");
        }
        // None of them is what was cast, and they disagree.
        assert_eq!(descriptor_from("http://media.example.com/other.mp4", Some(didl)).duration, None);
        let agree = didl.replace("0:00:30", "0:25:00");
        assert_eq!(descriptor_from("http://media.example.com/other.mp4", Some(&agree)).duration, secs(1500));
    }

    #[test]
    fn ignores_a_duration_that_is_not_hms() {
        let didl = r#"<DIDL-Lite><item><res duration="90">https://media.example.com/e1.mp4</res></item></DIDL-Lite>"#;
        assert_eq!(descriptor_from("https://media.example.com/e1.mp4", Some(didl)).duration, None);
    }

    #[test]
    fn ignores_an_implausible_or_overflowing_declared_duration() {
        for duration in ["5124095576030431:59:59", "101:00:00"] {
            let didl = format!(
                r#"<DIDL-Lite><item><res duration="{duration}">https://media.example.com/e1.mp4</res></item></DIDL-Lite>"#
            );
            assert_eq!(descriptor_from("https://media.example.com/e1.mp4", Some(&didl)).duration, None);
        }
        let didl =
            r#"<DIDL-Lite><item><res duration="0:00:00">https://media.example.com/e1.mp4</res></item></DIDL-Lite>"#;
        assert_eq!(
            descriptor_from("https://media.example.com/e1.mp4", Some(didl)).duration,
            Some(std::time::Duration::ZERO)
        );
    }

    #[test]
    fn broadcast_class_is_live() {
        let didl = r#"<DIDL-Lite><item><dc:title>TV</dc:title><upnp:class>object.item.videoItem.videoBroadcast</upnp:class></item></DIDL-Lite>"#;
        assert!(descriptor_from("https://media.example.com/ch1", Some(didl)).is_live());
    }
}
