//! Companion ingestion (ME-204): share a video page link to the receiver.
//!
//! The share-sheet flow needs no Castable app on the phone: a power user's
//! own tool (a Termux `termux-url-opener` script, an a-Shell Shortcut) POSTs
//! to `POST /cast` on the receiver's HTTP server — the one the DLNA control
//! already uses, so no new port, firewall rule or discovery story exists.
//! The body is one of two shapes:
//!
//! - **a bare page link** (the URL alone, or `{"url": …}`): an ordinary cast.
//!   When the host has a user-installed extractor the enhancement gate
//!   upgrades it (ME-203); without one it plays exactly as the link always
//!   did — nothing promised, nothing lost.
//! - **an extraction bundle**: the extractor JSON the phone produced itself
//!   (`yt-dlp -j` verbatim). The extraction then happened on the phone, so
//!   the receiver needs no extractor at all: the JSON joins the extraction
//!   venue below, keyed by the page link it belongs to, and the same cast
//!   picks it up at the gate. Selection by player capability, byte-range
//!   indexing and registration are the receiver's either way — one pipeline,
//!   two venues.
//!
//! This module is a sender adapter in the ME-191 sense: a cast submitted
//! here follows the same admission, ownership and takeover rules as any
//! sender's. Submission is fire-and-forget — the sender identity ends with
//! the request, so the cast turns communal and every controller (the
//! receiver's own screen included) operates it as usual.
//!
//! Trust is the LAN's, exactly as for DLNA control: anyone who may cast may
//! also attach an extraction, and the proxy's injection allowlist is what
//! extraction headers ever reach. The endpoint itself logs the peer, the
//! agent and the shape, never the link; once admitted, the cast logs exactly
//! what every cast logs.

use crate::enhance::{EnhanceError, ExtractFuture, Extraction, Extractor};
use castable_core::MediaDescriptor;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The ingestion endpoint's path on the receiver's HTTP server.
pub(crate) const PATH: &str = "/cast";

/// The largest body the endpoint reads. Extractions bigger than this are
/// refused rather than buffered; a power user's tool can strip the JSON to
/// the fields this pipeline reads. Matches half the local extractor's
/// stdout cap: wire input, unlike process output, arrives concurrently.
pub(crate) const MAX_BODY: usize = 4 * 1024 * 1024;

/// How long a phone-supplied extraction stays usable. The share and its
/// cast arrive together; the bound only has to outlive extraction, queueing
/// and the gate. Signed stream URLs expire independently of it.
const TTL: Duration = Duration::from_secs(10 * 60);
/// How many extractions are kept. The share flow is one at a time; the cap
/// only bounds what a flood of stale bundles can leave behind.
const CAPACITY: usize = 8;

/// The phone-supplied extraction venue: a small consumable store keyed by
/// page link, and an [`Extractor`] so the enhancement gate never knows which
/// venue answered. A hit is consumed once — every cast deserves the
/// extraction that arrived with it, not a stale one — then extraction falls
/// back to the optional inner venue (the host's user-installed program, when
/// it has one).
pub struct Extractions {
    entries: Mutex<HashMap<String, Entry>>,
    inner: Option<Arc<dyn Extractor>>,
}

struct Entry {
    extraction: Extraction,
    inserted: Instant,
}

impl Extractions {
    pub fn new(inner: Option<Arc<dyn Extractor>>) -> Self {
        Self { entries: Mutex::new(HashMap::new()), inner }
    }

    /// Stores an extraction for the page link it was made from, evicting the
    /// stale and then the oldest when full. `url` is the exact spelling the
    /// cast will carry: the gate looks up by the admitted URL, which is the
    /// sender's spelling unchanged apart from trimming.
    pub(crate) fn insert(&self, url: &str, extraction: Extraction) {
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|_, entry| entry.inserted.elapsed() < TTL);
        while entries.len() >= CAPACITY {
            let oldest = entries.iter().max_by_key(|(_, entry)| entry.inserted.elapsed()).map(|(url, _)| url.clone());
            let Some(oldest) = oldest else { break };
            entries.remove(&oldest);
        }
        entries.insert(url.to_owned(), Entry { extraction, inserted: Instant::now() });
    }

    /// The extraction stored for exactly this link, consumed, so a later
    /// cast of the same page does not reuse it. Expired entries never answer.
    fn take(&self, url: &str) -> Option<Extraction> {
        let mut entries = self.entries.lock().unwrap();
        match entries.get(url) {
            Some(entry) if entry.inserted.elapsed() < TTL => entries.remove(url).map(|entry| entry.extraction),
            _ => None,
        }
    }

    /// Whether an extraction waits for exactly this link, without consuming it.
    fn holds(&self, url: &str) -> bool {
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|_, entry| entry.inserted.elapsed() < TTL);
        entries.contains_key(url)
    }
}

impl Extractor for Extractions {
    fn extract<'a>(&'a self, url: &'a str) -> ExtractFuture<'a> {
        if let Some(extraction) = self.take(url) {
            return Box::pin(async move { Ok(extraction) });
        }
        match &self.inner {
            Some(inner) => inner.extract(url),
            None => Box::pin(async { Err(EnhanceError::ExtractorUnavailable) }),
        }
    }

    fn could_extract(&self, url: &str) -> bool {
        self.holds(url) || self.inner.as_ref().is_some_and(|inner| inner.could_extract(url))
    }
}

/// What one POST asks the receiver to play. A discriminated union: the bare
/// link carries no extraction, the bundle carries one keyed to its page.
#[derive(Debug, PartialEq)]
pub(crate) enum Ingestion {
    Link(MediaDescriptor),
    Bundle { media: MediaDescriptor, extraction: Extraction },
}

/// Why a POST was refused before reaching the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rejection {
    /// The body is neither a bare link, the `{"url": …}` shape nor
    /// extraction JSON (which carries `webpage_url` or `formats`).
    Shape,
    /// The link fails the cast host rule every sender's URL passes
    /// (http/https, not this computer), so no sender path could play it.
    Link,
}

impl Rejection {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Rejection::Shape => "expected a video page link or extractor JSON (webpage_url/formats)",
            Rejection::Link => "the link is not a web URL a sender may cast",
        }
    }
}

/// Reads one POST body into what it asks for. JSON is tried when the body
/// opens like it; anything else is read as the bare link itself, so a shell
/// one-liner needs no quoting ceremony.
pub(crate) fn parse(body: &str) -> Result<Ingestion, Rejection> {
    let trimmed = body.trim();
    if !trimmed.starts_with('{') {
        return link(trimmed).map(Ingestion::Link);
    }
    let value: serde_json::Value = serde_json::from_str(trimmed).map_err(|_| Rejection::Shape)?;
    let object = value.as_object().ok_or(Rejection::Shape)?;
    if object.contains_key("webpage_url") || object.contains_key("formats") {
        let page = ["webpage_url", "original_url"]
            .iter()
            .find_map(|key| object.get(*key).and_then(serde_json::Value::as_str))
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or(Rejection::Shape)?;
        let extraction = Extraction::parse(trimmed.as_bytes()).map_err(|_| Rejection::Shape)?;
        let mut media = link(page)?;
        media.title = extraction.title.clone();
        return Ok(Ingestion::Bundle { media, extraction });
    }
    let url = object.get("url").and_then(serde_json::Value::as_str).map(str::trim).ok_or(Rejection::Shape)?;
    link(url).map(Ingestion::Link)
}

/// A page link as the session will admit it: trimmed, a web URL. The store
/// key and the cast URL are this one string, so the gate's lookup matches by
/// construction.
fn link(url: &str) -> Result<MediaDescriptor, Rejection> {
    let url = castable_core::web_url(url).ok_or(Rejection::Link)?;
    Ok(MediaDescriptor::video(url))
}

/// Submits one accepted ingestion as a cast: SetUri then Play through a
/// sender identity that ends with the request, so the cast turns communal
/// once accepted — the receiver's screen and every controller operate it as
/// usual. A bundle's extraction is stored first; the gate's lookup cannot
/// run before the commands it belongs to are queued.
pub(crate) async fn submit(
    actor: &tokio::sync::mpsc::UnboundedSender<crate::actor::Msg>,
    venue: &Arc<Extractions>,
    ingestion: Ingestion,
) -> Result<(), crate::SenderError> {
    use castable_core::SenderCommand;
    let media = match &ingestion {
        Ingestion::Link(media) => media.clone(),
        Ingestion::Bundle { media, extraction } => {
            venue.insert(&media.url, extraction.clone());
            media.clone()
        }
    };
    let sender = crate::Sender { actor: actor.clone(), id: castable_core::SenderId::default() };
    sender.command(SenderCommand::SetUri(media)).await?;
    sender.command(SenderCommand::Play).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn extraction_json() -> String {
        json!({
            "webpage_url": "https://media.example.com/watch/episode",
            "title": "Shared Episode",
            "formats": [{
                "url": "https://cdn.example.com/video.mp4",
                "vcodec": "avc1.640028",
                "acodec": "mp4a.40.2",
                "height": 1080,
                "tbr": 2000.0,
                "ext": "mp4"
            }]
        })
        .to_string()
    }

    #[test]
    fn a_bare_link_parses_as_a_plain_cast() {
        for body in [
            "https://media.example.com/watch/episode",
            "  https://media.example.com/watch/episode  \n",
            r#"{"url": "https://media.example.com/watch/episode"}"#,
        ] {
            let ingestion = parse(body).unwrap_or_else(|rejection| panic!("{body}: {}", rejection.reason()));
            let Ingestion::Link(media) = ingestion else { panic!("{body}: not a link") };
            assert_eq!(media.url, "https://media.example.com/watch/episode");
            assert_eq!(media.kind, castable_core::MediaKind::Video);
            assert_eq!(media.format(), None, "a page link must stay a page-link candidate");
        }
    }

    #[test]
    fn extractor_json_parses_as_a_bundle_keyed_to_its_page() {
        let ingestion = parse(&extraction_json()).unwrap();
        let Ingestion::Bundle { media, extraction } = ingestion else { panic!("not a bundle") };
        assert_eq!(media.url, "https://media.example.com/watch/episode");
        assert_eq!(media.title.as_deref(), Some("Shared Episode"));
        assert_eq!(extraction.formats.len(), 1);
    }

    #[test]
    fn a_single_format_extraction_without_a_formats_array_is_still_a_bundle() {
        let body = json!({
            "webpage_url": "https://media.example.com/watch/one",
            "title": "Single",
            "url": "https://cdn.example.com/video.mp4",
            "vcodec": "avc1.640028",
            "acodec": "mp4a.40.2",
            "ext": "mp4"
        })
        .to_string();
        let ingestion = parse(&body).unwrap();
        assert!(matches!(ingestion, Ingestion::Bundle { .. }), "single-format extraction dropped");
    }

    #[test]
    fn a_bundle_without_a_page_link_is_refused() {
        let body = json!({ "formats": [{ "url": "https://cdn.example.com/video.mp4" }] }).to_string();
        assert_eq!(parse(&body), Err(Rejection::Shape));
        let body = json!({ "webpage_url": "  " }).to_string();
        assert_eq!(parse(&body), Err(Rejection::Shape));
    }

    #[test]
    fn non_castable_links_and_non_shapes_are_refused() {
        for body in [
            "",
            "not a url",
            "ftp://media.example.com/watch",
            "https://localhost/watch",
            "https://127.0.0.1/watch",
            "file:///tmp/video.mp4",
            "{broken json",
            r#"{"no": "shape"}"#,
            "[1,2]",
        ] {
            assert!(parse(body).is_err(), "{body}");
        }
    }

    #[test]
    fn stored_extractions_answer_once_and_only_for_their_own_link() {
        let venue = Extractions::new(None);
        let extraction = Extraction::parse(extraction_json().as_bytes()).unwrap();
        venue.insert("https://media.example.com/watch/episode", extraction);
        assert!(venue.holds("https://media.example.com/watch/episode"));
        assert!(!venue.holds("https://media.example.com/watch/other"));
        assert!(venue.take("https://media.example.com/watch/episode").is_some());
        assert!(venue.take("https://media.example.com/watch/episode").is_none(), "consumed");
        assert!(!venue.holds("https://media.example.com/watch/episode"));
    }

    #[test]
    fn the_store_stays_bounded() {
        let venue = Extractions::new(None);
        let extraction = Extraction::parse(extraction_json().as_bytes()).unwrap();
        for n in 0..20 {
            venue.insert(&format!("https://media.example.com/watch/{n}"), extraction.clone());
        }
        assert_eq!(venue.entries.lock().unwrap().len(), CAPACITY);
        assert!(venue.holds("https://media.example.com/watch/19"), "newest kept");
        assert!(!venue.holds("https://media.example.com/watch/0"), "oldest evicted");
    }

    #[test]
    fn could_extract_follows_the_store_and_the_inner_venue() {
        struct Never;
        impl Extractor for Never {
            fn extract<'a>(&'a self, _url: &'a str) -> ExtractFuture<'a> {
                Box::pin(async { Err(EnhanceError::ExtractorUnavailable) })
            }
        }
        let bare = Extractions::new(None);
        assert!(!bare.could_extract("https://media.example.com/watch/episode"));
        let with_inner = Extractions::new(Some(Arc::new(Never)));
        assert!(with_inner.could_extract("https://media.example.com/watch/episode"), "the inner default is yes");
        let extraction = Extraction::parse(extraction_json().as_bytes()).unwrap();
        bare.insert("https://media.example.com/watch/episode", extraction);
        assert!(bare.could_extract("https://media.example.com/watch/episode"));
    }

    #[tokio::test]
    async fn the_store_is_an_extractor_of_last_resort() {
        let venue = Extractions::new(None);
        let extraction = Extraction::parse(extraction_json().as_bytes()).unwrap();
        venue.insert("https://media.example.com/watch/episode", extraction.clone());
        assert_eq!(venue.extract("https://media.example.com/watch/episode").await, Ok(extraction));
        assert_eq!(
            venue.extract("https://media.example.com/watch/episode").await,
            Err(EnhanceError::ExtractorUnavailable)
        );
    }
}
