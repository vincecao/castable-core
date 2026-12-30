//! Enhanced-quality playback through a user-installed extractor (ME-203).
//!
//! The receiver never ships, installs or updates extraction logic: the legal
//! constraint in the research report is the design constraint. A host may
//! point the receiver at an extractor program the person installed themselves
//! (yt-dlp), and this module turns a *page link* into the best stream the
//! player can decode:
//!
//! 1. ask the extractor what formats the page offers (one process, bounded
//!    time, no shell);
//! 2. select a format by player capability, never by site (H.264+AAC first,
//!    HEVC/AV1 only where the player says it decodes them);
//! 3. pick the best playable shape: an indexed file becomes a generated
//!    byte-range HLS playlist (`sidx`, ME-201); an HLS manifest or a file
//!    without an index passes through the proxy like a direct cast;
//! 4. hand the actor that answer; only the still-current actor registers it
//!    with the loopback stream proxy (ME-202) and loads its URL.
//!
//! Any failure — no extractor, a timeout, unparsable output, no supported
//! format or a rejected registration — makes the actor
//! play the sender's original load untouched. Nothing here
//! knows a site's name, API, signing or cookies; cookies reach the extractor
//! only as user-supplied arguments, which this module passes through.
//!
//! Mobile builds keep the pure parsing and selection (they are portable) but
//! have no extractor process seam or TLS client, so `run` always returns
//! `ExtractorUnavailable` there.

use castable_core::MediaDescriptor;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// The default budget for extraction and indexing together, and the budget
/// a phone-supplied bundle's indexing gets when the host configured nothing.
/// The process runner uses the same default so the two do not drift apart.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// The MIME every playlist-shaped enhancement answer plays under: generated
/// byte-range documents and an upstream HLS manifest are both HLS to the player.
pub(crate) const PLAYLIST_MIME: &str = "application/vnd.apple.mpegurl";

/// A future returned by [`Extractor::extract`]; boxed so the seam stays
/// dyn-safe for hosts that inject their own implementation.
pub type ExtractFuture<'a> = Pin<Box<dyn Future<Output = Result<Extraction, EnhanceError>> + Send + 'a>>;

/// The extractor-process seam. The only implementation shipped here runs a
/// program on this machine; a test or a host may inject its own.
pub trait Extractor: Send + Sync {
    /// Asks the extractor what `url` offers. `url` is a page link the
    /// receiver was explicitly given. The future may be dropped at any
    /// `.await` when the cast is replaced or stopped; implementations must
    /// release the resources they own on drop, as `ProcessExtractor` does
    /// with `kill_on_drop`.
    fn extract<'a>(&'a self, url: &'a str) -> ExtractFuture<'a>;

    /// Whether `extract` could plausibly answer for `url` right now: a
    /// conservative check that must never say no when extraction would
    /// succeed. The default is yes — a process extractor cannot know without
    /// running — so hosts written against ME-203 are unchanged. The gate
    /// consults it only after the phone-supplied store (ME-204) missed, so a
    /// receiver with neither a bundle nor an extractor never enters the gate
    /// at all: a bare page-link cast then plays exactly as before.
    fn could_extract(&self, _url: &str) -> bool {
        true
    }
}

/// What the receiver's player can decode. Selection expresses these facts,
/// never a site: a format is eligible only when its codec family is enabled
/// and its height fits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayerCapabilities {
    /// Highest height to select; `u32::MAX` means no limit.
    pub max_height: u32,
    pub h264: bool,
    pub hevc: bool,
    pub av1: bool,
}

impl Default for PlayerCapabilities {
    fn default() -> Self {
        Self { max_height: 1080, h264: true, hevc: false, av1: false }
    }
}

impl PlayerCapabilities {
    fn supports(&self, family: CodecFamily) -> bool {
        match family {
            CodecFamily::H264 => self.h264,
            CodecFamily::Hevc => self.hevc,
            CodecFamily::Av1 => self.av1,
            CodecFamily::Unsupported => false,
        }
    }
}

/// How local extraction is configured. `None` on a [`crate::Config`] means
/// the receiver has no extractor of its own; on desktop a phone-supplied
/// bundle (ME-204) can still enhance a share, with the conservative default
/// capabilities and timeout, because the ingestion endpoint is the
/// receiver's own. Mobile never enhances either way.
#[derive(Clone)]
pub struct EnhanceConfig {
    /// The user-installed extractor.
    pub extractor: Arc<dyn Extractor>,
    /// What the player can decode.
    pub capabilities: PlayerCapabilities,
    /// How long the whole enhancement may take before the original link plays.
    pub timeout: Duration,
}

impl EnhanceConfig {
    pub fn new(extractor: Arc<dyn Extractor>, capabilities: PlayerCapabilities) -> Self {
        Self { extractor, capabilities, timeout: DEFAULT_TIMEOUT }
    }
}

impl std::fmt::Debug for EnhanceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnhanceConfig")
            .field("capabilities", &self.capabilities)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// Why enhanced playback was not possible. Every variant means the same
/// thing to the actor: play the original load.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EnhanceError {
    /// No extractor program was found or it could not be started.
    #[error("extractor is unavailable")]
    ExtractorUnavailable,
    /// The extractor or enhancement pipeline failed (for a process extractor:
    /// it exited unsuccessfully or wrote too much).
    #[error("extractor failed")]
    ExtractorFailed,
    /// The extractor did not finish in time.
    #[error("extractor timed out")]
    Timeout,
    /// The extractor's output is not the JSON this module understands.
    #[error("extractor output is not usable")]
    Unparsable,
    /// No offered format fits the player's capabilities.
    #[error("no supported format")]
    NoFormat,
    /// A stream head could not be fetched.
    #[error("stream head could not be fetched")]
    Fetch,
}

/// One stream the extractor reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedFormat {
    /// Absolute http(s) URL of the stream bytes.
    pub url: String,
    /// Request headers the extractor says this URL needs. The proxy filters
    /// them through its injectable allowlist at registration.
    pub headers: Vec<(String, String)>,
    /// The video codec string (`avc1.640032`, `hev1.1.6.L93.B0`, ...), or
    /// `None` when the format carries no video.
    pub video_codec: Option<String>,
    /// The audio codec string (`mp4a.40.2`, `opus`, ...), or `None` when the
    /// format carries no audio.
    pub audio_codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Total bitrate in bits per second, when the extractor reports one.
    pub bandwidth: Option<u64>,
    /// The container extension (`mp4`, `m4v`, `webm`, ...), when known.
    pub extension: Option<String>,
    /// How the URL delivers the stream: a direct file or an HLS manifest.
    pub delivery: StreamDelivery,
    /// The multivariant playlist a variant format belongs to, when the
    /// extractor names one; preferred over the variant's own URL.
    pub manifest_url: Option<String>,
}

/// How an extracted stream URL delivers bytes. DASH manifests are dropped at
/// parse time: the proxy rewrites HLS playlists but has no DASH player path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamDelivery {
    /// Stream bytes at the URL itself.
    File,
    /// An HLS playlist the proxy serves like a directly-cast `.m3u8`.
    Hls,
}

impl ExtractedFormat {
    fn has_video(&self) -> bool {
        self.video_codec.as_deref().is_some_and(|codec| !codec.eq_ignore_ascii_case("none"))
    }

    fn has_audio(&self) -> bool {
        self.audio_codec.as_deref().is_some_and(|codec| !codec.eq_ignore_ascii_case("none"))
    }

    /// AAC is the one audio codec every player here decodes in fMP4; without
    /// per-player audio capabilities, anything else is not a safe enhancement.
    fn has_aac(&self) -> bool {
        self.audio_codec.as_deref().is_some_and(|codec| codec.to_ascii_lowercase().starts_with("mp4a"))
    }

    fn video_family(&self) -> CodecFamily {
        self.video_codec.as_deref().map_or(CodecFamily::Unsupported, codec_family)
    }

    /// Whether this URL passes the same http(s) host rule a cast URL passes.
    /// Indexed shapes need the stream bytes themselves; an HLS manifest is
    /// still a web URL, just not a file.
    fn is_web_url(&self) -> bool {
        castable_core::web_url(&self.url).is_some()
    }

    /// Byte-range generation needs fragmented MP4; a format that says it is
    /// another container would only fail later, after a wasted fetch. `m4a`
    /// is the audio-only MP4 container extractors report for AAC tracks.
    fn is_mp4(&self) -> bool {
        self.extension
            .as_deref()
            .is_none_or(|ext| matches!(ext.to_ascii_lowercase().as_str(), "mp4" | "m4v" | "mov" | "m4a"))
    }
}

/// What one extractor run reported.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Extraction {
    /// The page's title, when the extractor found one.
    pub title: Option<String>,
    /// The streams it offered, in its own order.
    pub formats: Vec<ExtractedFormat>,
}

impl Extraction {
    /// Parses the extractor's JSON. Only the fields this pipeline uses are
    /// read; unknown fields are ignored, so a newer extractor keeps working.
    pub fn parse(bytes: &[u8]) -> Result<Self, EnhanceError> {
        let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| EnhanceError::Unparsable)?;
        let object = value.as_object().ok_or(EnhanceError::Unparsable)?;
        let title = object
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned);
        let mut formats: Vec<ExtractedFormat> = object
            .get("formats")
            .and_then(serde_json::Value::as_array)
            .map(|formats| formats.iter().filter_map(format_from).collect())
            .unwrap_or_default();
        // Single-format extractors put the stream at the top level instead.
        if formats.is_empty() {
            formats.extend(format_from(&value));
        }
        Ok(Self { title, formats })
    }
}

/// The best stream for the player. `Combined` and `Split` are indexed into
/// generated byte-range playlists; `Hls` passes an upstream manifest through
/// the proxy like a direct cast. A direct file that turns out not to be
/// `sidx`-indexed degrades to plain proxy playback inside `prepare` — only
/// the fetch can tell, so it is not a selection shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    Combined(ExtractedFormat),
    Split { video: ExtractedFormat, audio: ExtractedFormat },
    Hls(ExtractedFormat),
}

/// Picks the best playable shape: highest resolution within
/// `capabilities.max_height` whose video codec family is supported (an unknown
/// height qualifies only when there is no height limit), bandwidth
/// breaking resolution ties and H.264 breaking codec ties because it is the
/// safest decode. Combined formats must carry AAC; a video-only format can
/// pair with the best AAC-only format. A higher resolution that cannot make a
/// playable shape never sinks a lower playable one; with no playable shape the
/// original link plays.
pub fn select(extraction: &Extraction, capabilities: &PlayerCapabilities) -> Option<Selection> {
    candidates(extraction, capabilities).into_iter().next()
}

/// Every playable shape in priority order: the file shape `select` would
/// choose first, the other file shape second, and the best HLS manifest
/// last. `run` prepares them in turn, so a shape whose head cannot be fetched
/// or indexed never sinks a lower playable one.
pub(crate) fn candidates(extraction: &Extraction, capabilities: &PlayerCapabilities) -> Vec<Selection> {
    // Indexed shapes only consider direct files: a playlist URL is not stream
    // bytes, and `is_mp4` describes the file container.
    let eligible =
        |format: &ExtractedFormat| format.delivery == StreamDelivery::File && format.is_web_url() && format.is_mp4();
    // The codec and height limits every video candidate shares, file or
    // manifest, so the two selection paths cannot drift apart.
    let video_capable = |format: &ExtractedFormat| {
        format.has_video()
            && format.height.map_or(capabilities.max_height == u32::MAX, |height| height <= capabilities.max_height)
            && capabilities.supports(format.video_family())
    };
    let video_eligible = |format: &ExtractedFormat| eligible(format) && video_capable(format);
    let combined = extraction
        .formats
        .iter()
        .filter(|format| video_eligible(format) && format.has_aac())
        .max_by(|a, b| video_order(a, b));
    let split_video = extraction
        .formats
        .iter()
        .filter(|format| video_eligible(format) && !format.has_audio())
        .max_by(|a, b| video_order(a, b));
    let split_audio = extraction
        .formats
        .iter()
        .filter(|format| eligible(format) && !format.has_video() && format.has_aac())
        .max_by(|a, b| a.bandwidth.cmp(&b.bandwidth));
    let split = split_video.zip(split_audio);
    let mut out = Vec::new();
    match (combined, split) {
        (Some(combined), Some((video, audio))) => {
            let file_split = || Selection::Split { video: video.clone(), audio: audio.clone() };
            let file_combined = || Selection::Combined(combined.clone());
            // Equal quality uses the single-file shape first: fewer moving
            // parts — but the split still stands as the fallback.
            if video_order(combined, video) == std::cmp::Ordering::Less {
                out.push(file_split());
                out.push(file_combined());
            } else {
                out.push(file_combined());
                out.push(file_split());
            }
        }
        (Some(combined), None) => out.push(Selection::Combined(combined.clone())),
        (None, Some((video, audio))) => out.push(Selection::Split { video: video.clone(), audio: audio.clone() }),
        (None, None) => {}
    }
    // No indexable file shape needed for the manifest to qualify: it is the
    // last resort under the same codec, height and audio limits — a manifest
    // has no separate audio leg to pair with, so muxed audio must be AAC and
    // a video-only variant must name a master whose renditions carry audio,
    // or it would play silent.
    out.extend(
        extraction
            .formats
            .iter()
            .filter(|format| {
                format.delivery == StreamDelivery::Hls
                    && format.is_web_url()
                    && video_capable(format)
                    && (format.has_aac() || (!format.has_audio() && format.manifest_url.is_some()))
            })
            .max_by(|a, b| video_order(a, b))
            .map(|format| Selection::Hls(format.clone())),
    );
    out
}

/// Quality order shared by combined and split video candidates. `max_by`
/// receives the better format for `Ordering::Greater`.
fn video_order(a: &ExtractedFormat, b: &ExtractedFormat) -> std::cmp::Ordering {
    let rank = |format: &ExtractedFormat| (format.height.unwrap_or(0), format.bandwidth.unwrap_or(0));
    rank(a).cmp(&rank(b)).then_with(|| codec_rank(a.video_family()).cmp(&codec_rank(b.video_family())))
}

/// Decode-safety rank used only to break otherwise equal quality ties.
fn codec_rank(family: CodecFamily) -> u8 {
    match family {
        CodecFamily::H264 => 3,
        CodecFamily::Hevc => 2,
        CodecFamily::Av1 => 1,
        CodecFamily::Unsupported => 0,
    }
}

/// Whether a load is a page link enhancement may look at. A direct media
/// file (a known container suffix or MIME) is never touched: the research
/// report's identity constraint says a bare file URL carries no usable video
/// identity, and the enhancement applies only to links explicitly given as
/// pages.
pub fn is_page_link(media: &MediaDescriptor) -> bool {
    media.kind == castable_core::MediaKind::Video && !media.is_live() && !media.names_playable_media()
}

/// What a successful enhancement hands the actor. Registration is deliberately
/// not done here: the pipeline runs concurrently with the session, so only the
/// actor may commit these documents after it has checked the load is still current.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Enhanced {
    /// Receiver-generated byte-range HLS documents.
    Generated {
        /// The page's title, for a cast that arrived without one.
        title: Option<String>,
        /// The main generated playlist.
        playlist: String,
        /// Generated media playlists a split selection's main document names.
        playlists: Vec<crate::proxy::GeneratedPlaylist>,
        /// Byte sources the generated documents reference.
        sources: Vec<crate::proxy::GeneratedSource>,
    },
    /// An upstream stream the proxy serves like a cast URL: an HLS manifest
    /// (playlist rewrite applies) or a direct file (plain passthrough).
    Passthrough {
        /// The page's title, for a cast that arrived without one.
        title: Option<String>,
        /// The canonical upstream URL to register.
        url: String,
        /// The container MIME the played descriptor carries; it also tells the
        /// proxy session whether the upstream is a playlist.
        mime: String,
        /// The extractor-reported headers the upstream fetches may carry.
        headers: Vec<(String, String)>,
    },
}

impl Enhanced {
    /// The page's title either shape carries, for a cast that arrived without one.
    pub(crate) fn title(&self) -> Option<String> {
        match self {
            Self::Generated { title, .. } | Self::Passthrough { title, .. } => title.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodecFamily {
    H264,
    Hevc,
    Av1,
    Unsupported,
}

fn codec_family(codec: &str) -> CodecFamily {
    let codec = codec.to_ascii_lowercase();
    if codec.starts_with("avc1") || codec.starts_with("avc3") || codec.starts_with("h264") {
        CodecFamily::H264
    } else if codec.starts_with("hev1") || codec.starts_with("hvc1") || codec.starts_with("hevc") {
        CodecFamily::Hevc
    } else if codec.starts_with("av01") || codec.starts_with("av1") {
        CodecFamily::Av1
    } else {
        CodecFamily::Unsupported
    }
}

/// Reads one `formats[]` entry (or a single-format top-level object). A
/// playlist URL (`m3u8`) is kept as an HLS delivery candidate: the proxy
/// already serves upstream playlists like a direct cast. DASH manifests are
/// still dropped — there is no player path for them.
fn format_from(value: &serde_json::Value) -> Option<ExtractedFormat> {
    let object = value.as_object()?;
    let url = object.get("url")?.as_str()?.trim().to_owned();
    if url.is_empty() {
        return None;
    }
    let protocol = object.get("protocol").and_then(serde_json::Value::as_str).unwrap_or("").to_ascii_lowercase();
    // An m3u8 protocol names a playlist outright; for http(s) (or no
    // protocol) the canonical extension rule also catches a manifest named
    // at the query's end. Any other protocol is dropped, playlist suffix or
    // not — there is no delivery path for it.
    let http = protocol.is_empty() || matches!(protocol.as_str(), "http" | "https");
    let hls = protocol.contains("m3u8") || (http && castable_core::extension(&url) == "m3u8");
    if !hls && !http {
        return None;
    }
    let delivery = if hls { StreamDelivery::Hls } else { StreamDelivery::File };
    let text = |key: &str| {
        object
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty() && !text.eq_ignore_ascii_case("none"))
            .map(str::to_owned)
    };
    let headers = object
        .get("http_headers")
        .and_then(serde_json::Value::as_object)
        .map(|headers| {
            headers.iter().filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned()))).collect()
        })
        .unwrap_or_default();
    let number = |key: &str| object.get(key).and_then(serde_json::Value::as_u64);
    Some(ExtractedFormat {
        url,
        headers,
        video_codec: text("vcodec"),
        audio_codec: text("acodec"),
        width: number("width").and_then(|width| u32::try_from(width).ok()),
        height: number("height").and_then(|height| u32::try_from(height).ok()),
        // `tbr` is kilobits per second.
        bandwidth: object.get("tbr").and_then(serde_json::Value::as_f64).map(|tbr| (tbr * 1000.0) as u64),
        extension: text("ext"),
        delivery,
        // A manifest URL that fails the cast host rule is dropped here so
        // selection and `prepare` fall back to the variant's own URL.
        manifest_url: text("manifest_url").filter(|url| castable_core::web_url(url).is_some()),
    })
}

/// Where one enhancement's extraction comes from. A discriminated union: a
/// phone-supplied bundle is already claimed at the gate, so no extraction
/// step remains for it; anything else is the host's extractor, asked now.
pub(crate) enum ExtractionInput {
    Preloaded(Extraction),
    Extract(Arc<dyn Extractor>),
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) use imp::run;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use imp::ProcessExtractor;

#[cfg(any(target_os = "android", target_os = "ios"))]
pub(crate) async fn run(
    _input: ExtractionInput,
    _capabilities: PlayerCapabilities,
    _timeout: Duration,
    _proxy: &crate::proxy::Proxy,
    _page_url: &str,
    _descriptor_headers: &BTreeMap<String, String>,
) -> Result<Enhanced, EnhanceError> {
    Err(EnhanceError::ExtractorUnavailable)
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod imp {
    use super::*;
    use crate::byterange::{self, IndexError, StreamIndex};
    use crate::proxy::{GeneratedPlaylist, GeneratedSource, Proxy};
    use std::path::PathBuf;
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    /// The first head fetch; the index sits in the first tens of kilobytes.
    const HEAD_START: u64 = 64 * 1024;
    /// The largest head prefix worth fetching before giving up.
    const HEAD_MAX: u64 = 4 * 1024 * 1024;
    /// Enough of a playlist response to see its `#EXTM3U` first line.
    const PLAYLIST_HEAD: usize = 8 * 1024;
    const HEAD_TIMEOUT: Duration = Duration::from_secs(15);
    const BODY_IDLE: Duration = Duration::from_secs(10);
    /// Extractor JSON larger than this is refused rather than buffered.
    const STDOUT_LIMIT: usize = 8 * 1024 * 1024;
    /// Synthetic URLs the generated multivariant playlist names. They never
    /// resolve; the proxy serves their text from the registration.
    const VIDEO_PLAYLIST_URL: &str = "https://generated.invalid/video.m3u8";
    const AUDIO_PLAYLIST_URL: &str = "https://generated.invalid/audio.m3u8";

    /// Runs a user-installed extractor program (in practice yt-dlp).
    ///
    /// The program and its extra arguments come from the host, never from a
    /// sender. A bare program name uses the operating system's `PATH` search;
    /// a path pins a configured location. The page URL is the only per-cast
    /// argument and is passed after
    /// `--` as one argv entry, never through a shell. Cookies and other login
    /// state travel as user-supplied arguments: this module never reads or
    /// writes them.
    #[derive(Clone)]
    pub struct ProcessExtractor {
        program: PathBuf,
        args: Vec<String>,
        timeout: Duration,
    }

    impl std::fmt::Debug for ProcessExtractor {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            // Extractor arguments are the cookie/login hook: never print them.
            f.debug_struct("ProcessExtractor").field("program", &self.program).field("args", &self.args.len()).finish()
        }
    }

    impl ProcessExtractor {
        pub fn new(program: impl Into<PathBuf>, args: Vec<String>) -> Self {
            Self { program: program.into(), args, timeout: DEFAULT_TIMEOUT }
        }

        /// How long one run may take before it is killed and the load falls
        /// back. The pipeline's own budget is usually the same or shorter;
        /// this inner guard still ends a hung child when the host chooses a
        /// longer overall budget.
        pub fn with_timeout(mut self, timeout: Duration) -> Self {
            self.timeout = timeout;
            self
        }
    }

    impl Extractor for ProcessExtractor {
        fn extract<'a>(&'a self, url: &'a str) -> ExtractFuture<'a> {
            Box::pin(async move {
                let run = async {
                    let mut child = tokio::process::Command::new(&self.program)
                        .args(&self.args)
                        .args(["-j", "--no-playlist", "--no-warnings", "--"])
                        .arg(url)
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .kill_on_drop(true)
                        .spawn()
                        .map_err(|_| EnhanceError::ExtractorUnavailable)?;
                    let mut stdout = child.stdout.take().ok_or(EnhanceError::ExtractorFailed)?;
                    let mut out = Vec::new();
                    // One byte past the limit tells "exactly at the limit" from
                    // "truncated at it".
                    (&mut stdout)
                        .take(STDOUT_LIMIT as u64 + 1)
                        .read_to_end(&mut out)
                        .await
                        .map_err(|_| EnhanceError::ExtractorFailed)?;
                    if out.len() > STDOUT_LIMIT {
                        let _ = child.kill().await;
                        return Err(EnhanceError::ExtractorFailed);
                    }
                    let status = child.wait().await.map_err(|_| EnhanceError::ExtractorFailed)?;
                    if !status.success() {
                        return Err(EnhanceError::ExtractorFailed);
                    }
                    Extraction::parse(&out)
                };
                // Dropping the future drops the child, and `kill_on_drop`
                // ends it: a slow extractor never outlives its cast.
                tokio::time::timeout(self.timeout, run).await.unwrap_or(Err(EnhanceError::Timeout))
            })
        }
    }

    /// One run of the whole pipeline: extract, select and index. Registration
    /// is the actor's commit step once it knows this run is still current.
    pub(crate) async fn run(
        input: ExtractionInput,
        capabilities: PlayerCapabilities,
        timeout: Duration,
        proxy: &Proxy,
        page_url: &str,
        descriptor_headers: &BTreeMap<String, String>,
    ) -> Result<Enhanced, EnhanceError> {
        let work = async {
            let extraction = match input {
                ExtractionInput::Preloaded(extraction) => extraction,
                ExtractionInput::Extract(extractor) => extractor.extract(page_url).await?,
            };
            // Head checks send the same header set the committed session
            // will — extractor headers plus the descriptor's Referer/
            // User-Agent gap-fill — so a probe never verifies headers
            // playback would not send. Shapes are tried best-first: a head
            // that cannot be fetched or indexed never sinks a lower one.
            let mut first_error = None;
            for selection in candidates(&extraction, &capabilities) {
                match prepare(proxy.client(), &selection, extraction.title.clone(), descriptor_headers).await {
                    Ok(enhanced) => return Ok(enhanced),
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                }
            }
            Err(first_error.unwrap_or(EnhanceError::NoFormat))
        };
        // The host's budget covers indexing too: an extractor that answers but
        // points at a stalls-forever CDN must still return the original load.
        // Dropping the work future cancels its fetch, and the process runner's
        // own timeout/kill_on_drop covers its child.
        tokio::time::timeout(timeout, work).await.unwrap_or(Err(EnhanceError::Timeout))
    }

    async fn prepare(
        client: &reqwest::Client,
        selection: &Selection,
        title: Option<String>,
        descriptor_headers: &BTreeMap<String, String>,
    ) -> Result<Enhanced, EnhanceError> {
        match selection {
            Selection::Combined(format) => {
                let format = with_canonical_url(format)?;
                match fetch_stream_head(client, &format, descriptor_headers).await {
                    Ok(StreamHead::Indexed(index)) => Ok(Enhanced::Generated {
                        title,
                        playlist: byterange::media_playlist(&index, &format.url),
                        playlists: Vec::new(),
                        sources: vec![source(&format, descriptor_headers)],
                    }),
                    // What the URL really serves decides the passthrough
                    // shape: a playlist plays as HLS, MP4-family bytes as
                    // their container. Anything else already failed inside
                    // `classify_passthrough`.
                    Ok(StreamHead::Playlist) => Ok(Enhanced::Passthrough {
                        title,
                        url: format.url.clone(),
                        mime: PLAYLIST_MIME.to_owned(),
                        headers: format.headers.clone(),
                    }),
                    Ok(StreamHead::File) => Ok(passthrough(&format, title)),
                    Err(error) => Err(error),
                }
            }
            Selection::Hls(format) => {
                // The selected variant's playlist is what the capability
                // checks validated; a master would hand the player variants
                // above them, so the variant plays first and the named
                // manifest is only the fallback for a variant URL that does
                // not itself answer a playlist.
                let variant = canonical_url(&format.url)?;
                let manifest = format.manifest_url.as_deref().map(canonical_url).transpose()?;
                let mut result = Err(EnhanceError::NoFormat);
                for url in [variant].into_iter().chain(manifest) {
                    match fetch_playlist_head(client, &url, &format.headers, descriptor_headers).await {
                        Ok(()) => {
                            return Ok(Enhanced::Passthrough {
                                title,
                                url,
                                mime: PLAYLIST_MIME.to_owned(),
                                headers: format.headers.clone(),
                            });
                        }
                        Err(error) => result = Err(error),
                    }
                }
                result
            }
            Selection::Split { video, audio } => {
                let video = with_canonical_url(video)?;
                let audio = with_canonical_url(audio)?;
                // The synthetic playlist names are registry keys; a byte source
                // colliding with one would be served as the wrong document.
                if [video.url.as_str(), audio.url.as_str()]
                    .into_iter()
                    .any(|url| url == VIDEO_PLAYLIST_URL || url == AUDIO_PLAYLIST_URL)
                {
                    return Err(EnhanceError::NoFormat);
                }
                // Both halves must index: half a playlist is not playable, and
                // the original link still is.
                let (video_head, audio_head) = tokio::try_join!(
                    fetch_stream_head(client, &video, descriptor_headers),
                    fetch_stream_head(client, &audio, descriptor_headers)
                )?;
                let (StreamHead::Indexed(video_index), StreamHead::Indexed(audio_index)) = (video_head, audio_head)
                else {
                    return Err(EnhanceError::NoFormat);
                };
                let codecs = codecs(&video, &audio);
                let playlist = byterange::multivariant_playlist(
                    &byterange::VideoVariant {
                        uri: VIDEO_PLAYLIST_URL,
                        bandwidth: bandwidth(&video, &audio),
                        codecs: &codecs,
                        resolution: video.width.zip(video.height),
                    },
                    &byterange::AudioRendition { uri: AUDIO_PLAYLIST_URL, name: "Audio" },
                );
                Ok(Enhanced::Generated {
                    title,
                    playlist,
                    playlists: vec![
                        GeneratedPlaylist {
                            url: VIDEO_PLAYLIST_URL.to_owned(),
                            text: byterange::media_playlist(&video_index, &video.url),
                        },
                        GeneratedPlaylist {
                            url: AUDIO_PLAYLIST_URL.to_owned(),
                            text: byterange::media_playlist(&audio_index, &audio.url),
                        },
                    ],
                    sources: vec![source(&video, descriptor_headers), source(&audio, descriptor_headers)],
                })
            }
        }
    }

    /// The passthrough shape for a direct file: canonical URL, container MIME
    /// and the extractor's headers, exactly what a plain proxy session needs.
    fn passthrough(format: &ExtractedFormat, title: Option<String>) -> Enhanced {
        Enhanced::Passthrough {
            title,
            url: format.url.clone(),
            mime: file_mime(format).to_owned(),
            headers: format.headers.clone(),
        }
    }

    /// The container MIME a passthrough file claims, from the extractor's
    /// extension; `video/mp4` is the MP4-family default `is_mp4` implies —
    /// the same mapping `didl::guess_from_url` and `MediaDescriptor::format`
    /// already agree on.
    fn file_mime(format: &ExtractedFormat) -> &'static str {
        match format.extension.as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("m4a") => "audio/mp4",
            Some("mov") => "video/quicktime",
            _ => "video/mp4",
        }
    }

    /// The spelling the URL parser canonically fetches and the proxy registry
    /// keys. Generated playlists must carry this encoded form, not the raw
    /// extractor spelling: `media_playlist` performs no escaping, and the
    /// synthetic-document collision check must compare the same key the proxy
    /// will register.
    fn with_canonical_url(format: &ExtractedFormat) -> Result<ExtractedFormat, EnhanceError> {
        let mut format = format.clone();
        format.url = canonical_url(&format.url)?;
        Ok(format)
    }

    fn canonical_url(url: &str) -> Result<String, EnhanceError> {
        Ok(reqwest::Url::parse(url).map_err(|_| EnhanceError::NoFormat)?.into())
    }

    /// A generated byte source carries the same merged header set an upstream
    /// session sends, so generated playback never fetches with fewer headers
    /// than the head check that admitted it.
    fn source(format: &ExtractedFormat, descriptor_headers: &BTreeMap<String, String>) -> GeneratedSource {
        GeneratedSource {
            url: format.url.clone(),
            headers: crate::proxy::session_headers(&format.headers, descriptor_headers),
        }
    }

    fn bandwidth(video: &ExtractedFormat, audio: &ExtractedFormat) -> u32 {
        let total = video.bandwidth.unwrap_or(0).saturating_add(audio.bandwidth.unwrap_or(0));
        u32::try_from(total).unwrap_or(u32::MAX).max(1)
    }

    /// `CODECS` for the variant: the extractor's own strings when they are
    /// safe playlist values, else the family's conventional default so a
    /// player never receives a malformed attribute.
    fn codecs(video: &ExtractedFormat, audio: &ExtractedFormat) -> String {
        let video = video.video_codec.as_deref().filter(|codec| playlist_safe(codec)).unwrap_or_else(|| {
            match video.video_family() {
                CodecFamily::Hevc => "hvc1.1.6.L93.B0",
                CodecFamily::Av1 => "av01.0.05M.08",
                _ => "avc1.4d401f",
            }
        });
        let audio = audio.audio_codec.as_deref().filter(|codec| playlist_safe(codec)).unwrap_or("mp4a.40.2");
        format!("{video},{audio}")
    }

    /// A codec string is an HLS attribute value: letters, digits and the few
    /// separators RFC 6381 uses. Anything else would end the attribute early.
    fn playlist_safe(codec: &str) -> bool {
        !codec.is_empty() && codec.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    }

    /// What a fetched stream head turned out to be.
    enum StreamHead {
        /// A ranged head whose `sidx` parsed: generated playlists are safe.
        Indexed(StreamIndex),
        /// An HLS manifest served where file bytes were expected.
        Playlist,
        /// MP4-family bytes that cannot back generated playlists — no index,
        /// or a range-ignoring upstream. Plain proxy playback is the shape.
        File,
    }

    /// Fetches the head and classifies what it can become. Only a ranged,
    /// `sidx`-indexed head generates playlists: a range-ignoring upstream and
    /// a file without an index both degrade to proxy passthrough, and bytes
    /// that are neither MP4-family nor a playlist fail the enhancement.
    async fn fetch_stream_head(
        client: &reqwest::Client,
        format: &ExtractedFormat,
        descriptor_headers: &BTreeMap<String, String>,
    ) -> Result<StreamHead, EnhanceError> {
        let mut len = HEAD_START;
        loop {
            let (head, ranged) = fetch_head(client, format, len, descriptor_headers).await?;
            if !ranged {
                return classify_passthrough(&head);
            }
            match byterange::parse_stream_index(&head) {
                Ok(index) => return Ok(StreamHead::Indexed(index)),
                // Only a full prefix can justify asking for more: a short
                // response means the stream ended, not that the index moved.
                Err(IndexError::Truncated) if len < HEAD_MAX && head.len() as u64 >= len => {
                    // Media data already started: no top-level sidx can still
                    // appear, so growing the prefix would only waste upstream
                    // bytes on an answer already known.
                    if byterange::media_reached(&head) {
                        return classify_passthrough(&head);
                    }
                    len = (len * 2).min(HEAD_MAX);
                }
                Err(_) => return classify_passthrough(&head),
            }
        }
    }

    /// The passthrough shape a fetched-but-unindexed head earns. Committing
    /// bytes that are neither a playlist nor MP4-family under a container
    /// MIME would only fail later in the player, so they fail here instead.
    fn classify_passthrough(head: &[u8]) -> Result<StreamHead, EnhanceError> {
        if playlist_head(head) {
            Ok(StreamHead::Playlist)
        } else if mp4_family_head(head) {
            Ok(StreamHead::File)
        } else {
            Err(EnhanceError::NoFormat)
        }
    }

    /// Whether a fetched head is an HLS playlist document: `#EXTM3U` first,
    /// tolerating a byte-order mark like the proxy's own playlist check.
    fn playlist_head(head: &[u8]) -> bool {
        String::from_utf8_lossy(head).trim_start_matches('\u{feff}').trim_start().starts_with("#EXTM3U")
    }

    /// Whether a fetched head opens like an MP4-family file: a plausible box
    /// header naming a known container box. Separates media bytes from a
    /// playlist or error page before a passthrough claims a container MIME.
    fn mp4_family_head(head: &[u8]) -> bool {
        if head.len() < 8 {
            return false;
        }
        let size = u32::from_be_bytes(head[..4].try_into().expect("4 bytes"));
        // 0 extends to end of data and 1 introduces a 64-bit largesize; both
        // are legal. Anything smaller than the 8-byte header is not a box.
        if !(size == 0 || size == 1 || size >= 8) {
            return false;
        }
        matches!(&head[4..8], b"ftyp" | b"styp" | b"moov" | b"free" | b"skip" | b"wide" | b"mdat")
    }

    /// The GET every head fetch shares: identity encoding, the merged
    /// upstream headers, and manual redirects so each hop passes the cast
    /// host rule. `range` asks for a byte prefix; `None` fetches a document.
    async fn fetch_response(
        client: &reqwest::Client,
        url: &str,
        headers: &[(String, String)],
        range: Option<u64>,
    ) -> Result<reqwest::Response, EnhanceError> {
        let mut url = reqwest::Url::parse(url).map_err(|_| EnhanceError::NoFormat)?;
        // Redirects are followed by hand here for the same reason the proxy's
        // client disables automatic redirects: every hop gets the host rule a
        // cast URL gets, validated against the originally extracted URL.
        let anchor = url.clone();
        let mut redirects = 0;
        loop {
            // Byte offsets are positions in the encoded representation. Asking
            // for gzip would let transparent decompression shift every indexed byte.
            let mut request = client.get(url.clone()).header(reqwest::header::ACCEPT_ENCODING, "identity");
            if let Some(len) = range {
                request = request.header(reqwest::header::RANGE, format!("bytes=0-{}", len.saturating_sub(1)));
            }
            for (name, value) in crate::proxy::injection_headers(headers) {
                request = request.header(name, value);
            }
            let response = tokio::time::timeout(HEAD_TIMEOUT, request.send())
                .await
                .map_err(|_| EnhanceError::Fetch)?
                .map_err(|_| EnhanceError::Fetch)?;
            match crate::proxy::redirect_location(&response, &url, &anchor) {
                crate::proxy::RedirectLocation::NotRedirect => {}
                crate::proxy::RedirectLocation::Target(next) => {
                    if redirects == crate::proxy::MAX_REDIRECTS {
                        return Err(EnhanceError::Fetch);
                    }
                    redirects += 1;
                    url = next;
                    continue;
                }
                crate::proxy::RedirectLocation::Invalid => return Err(EnhanceError::Fetch),
            }
            return Ok(response);
        }
    }

    /// Reads at most `cap` bytes of a response body; each chunk is bounded by
    /// `BODY_IDLE` so a stalled upstream cannot hang the pipeline.
    async fn read_prefix(mut response: reqwest::Response, cap: u64) -> Result<Vec<u8>, EnhanceError> {
        let mut out = Vec::with_capacity(cap as usize);
        while (out.len() as u64) < cap {
            let chunk = tokio::time::timeout(BODY_IDLE, response.chunk())
                .await
                .map_err(|_| EnhanceError::Fetch)?
                .map_err(|_| EnhanceError::Fetch)?;
            let Some(chunk) = chunk else { break };
            let room = (cap - out.len() as u64) as usize;
            out.extend_from_slice(&chunk[..chunk.len().min(room)]);
        }
        if out.is_empty() {
            return Err(EnhanceError::Fetch);
        }
        Ok(out)
    }

    /// Fetches a head prefix, reporting whether the upstream honoured `Range`.
    /// A `206` answer's offsets are trustworthy for indexing; a `200` answer
    /// is the whole file from byte 0 — its head still sniffs correctly, but
    /// generated fragment playlists could never fetch nonzero offsets, so the
    /// caller must not index it.
    async fn fetch_head(
        client: &reqwest::Client,
        format: &ExtractedFormat,
        len: u64,
        descriptor_headers: &BTreeMap<String, String>,
    ) -> Result<(Vec<u8>, bool), EnhanceError> {
        let headers = crate::proxy::session_headers(&format.headers, descriptor_headers);
        let response = fetch_response(client, &format.url, &headers, Some(len)).await?;
        match response.status() {
            reqwest::StatusCode::PARTIAL_CONTENT => Ok((read_prefix(response, len).await?, true)),
            reqwest::StatusCode::OK => Ok((read_prefix(response, len).await?, false)),
            _ => Err(EnhanceError::Fetch),
        }
    }

    /// Confirms an HLS candidate really serves a playlist before the actor
    /// commits to it: reachable, and `#EXTM3U` first. A manifest that fails
    /// either check makes the whole enhancement fall back, exactly like an
    /// extraction that offered nothing playable.
    async fn fetch_playlist_head(
        client: &reqwest::Client,
        url: &str,
        headers: &[(String, String)],
        descriptor_headers: &BTreeMap<String, String>,
    ) -> Result<(), EnhanceError> {
        let headers = crate::proxy::session_headers(headers, descriptor_headers);
        let response = fetch_response(client, url, &headers, None).await?;
        if !response.status().is_success() {
            return Err(EnhanceError::Fetch);
        }
        let head = read_prefix(response, PLAYLIST_HEAD as u64).await?;
        if playlist_head(&head) {
            return Ok(());
        }
        Err(EnhanceError::NoFormat)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::{Read, Write};
        use std::net::{IpAddr, Ipv4Addr, TcpListener};
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        /// One MP4 box: size, type, payload.
        fn bx(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = (payload.len() as u32 + 8).to_be_bytes().to_vec();
            out.extend_from_slice(typ);
            out.extend_from_slice(payload);
            out
        }

        /// MP4-family bytes without an `sidx`: ftyp plus a 64-byte moov.
        fn unindexed_head() -> Vec<u8> {
            let mut head = bx(b"ftyp", b"isom\0\0\0\0isom");
            head.extend_from_slice(&bx(b"moov", &[7u8; 64]));
            head
        }

        /// One minimal fragmented-MP4 head: ftyp, a 64-byte moov, then a
        /// version-1 sidx describing one fragment.
        fn head() -> Vec<u8> {
            let mut sidx = vec![1, 0, 0, 0];
            sidx.extend_from_slice(&1u32.to_be_bytes());
            sidx.extend_from_slice(&16000u32.to_be_bytes());
            sidx.extend_from_slice(&0u64.to_be_bytes());
            sidx.extend_from_slice(&0u64.to_be_bytes());
            sidx.extend_from_slice(&[0, 0]);
            sidx.extend_from_slice(&1u16.to_be_bytes());
            sidx.extend_from_slice(&1000u32.to_be_bytes());
            sidx.extend_from_slice(&80000u32.to_be_bytes());
            sidx.extend_from_slice(&0u32.to_be_bytes());
            let mut head = unindexed_head();
            head.extend_from_slice(&bx(b"sidx", &sidx));
            head
        }

        /// Serves `body` for any request, answering `206` and honouring a
        /// `Range` prefix, so the head fetch is exercised like a real CDN.
        fn serve(body: Vec<u8>) -> String {
            serve_at(IpAddr::V4(Ipv4Addr::LOCALHOST), body).0
        }

        /// `serve` on a chosen local address — the cast host rule refuses
        /// loopback, so tests that must pass `is_web_url` bind a LAN address —
        /// returning the URL and a count of accepted connections.
        fn serve_at(ip: IpAddr, body: Vec<u8>) -> (String, Arc<AtomicUsize>) {
            let listener = TcpListener::bind((ip, 0)).unwrap();
            let addr = listener.local_addr().unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&hits);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    seen.fetch_add(1, AtomicOrdering::SeqCst);
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    let start = request
                        .split("range: bytes=")
                        .nth(1)
                        .and_then(|rest| rest.split('-').next())
                        .and_then(|start| start.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    let slice = body.get(start..).unwrap_or_default();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = stream.write_all(slice);
                }
            });
            (format!("http://{addr}/stream.mp4"), hits)
        }

        /// Serves `body` as one complete `200` response even when the request
        /// asks for a range: the upstream cannot honestly back a byte-range
        /// playlist, however well its head happens to parse.
        fn serve_unranged(body: Vec<u8>) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(&body);
                }
            });
            format!("http://{addr}/stream.mp4")
        }

        /// Answers the first request with a redirect to `/final.m3u8`, then
        /// serves `body` there: the head fetch must follow it by hand.
        fn serve_redirect(body: Vec<u8>) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                let mut redirected = false;
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    if !redirected {
                        redirected = true;
                        let _ = write!(
                            stream,
                            "HTTP/1.1 302 Found\r\nLocation: /final.m3u8\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        continue;
                    }
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(&body);
                }
            });
            format!("http://{addr}/start.m3u8")
        }

        fn format(url: &str) -> ExtractedFormat {
            ExtractedFormat {
                url: url.into(),
                headers: vec![("Referer".into(), "https://media.example.com/".into())],
                video_codec: Some("avc1.640028".into()),
                audio_codec: Some("none".into()),
                width: Some(1920),
                height: Some(1080),
                bandwidth: Some(2_000_000),
                extension: Some("mp4".into()),
                delivery: StreamDelivery::File,
                manifest_url: None,
            }
        }

        #[tokio::test]
        async fn fetches_the_head_and_generates_a_byte_range_playlist() {
            let url = serve(head());
            let prepared = prepare(&reqwest::Client::new(), &Selection::Combined(format(&url)), None, &BTreeMap::new())
                .await
                .unwrap();
            let Enhanced::Generated { playlist, playlists, sources, .. } = prepared else {
                panic!("an indexed stream must generate playlists");
            };
            assert!(playlist.contains("#EXT-X-BYTERANGE:1000@"));
            assert!(playlist.contains("#EXT-X-ENDLIST"));
            assert_eq!(sources.len(), 1);
            assert_eq!(sources[0].url, url);
            assert!(playlists.is_empty());
        }

        #[tokio::test]
        async fn split_streams_become_a_multivariant_playlist_with_two_documents() {
            let video_url = serve(head());
            let audio_url = serve(head());
            let mut audio = format(&audio_url);
            audio.video_codec = Some("none".into());
            audio.audio_codec = Some("mp4a.40.2".into());
            let selection = Selection::Split { video: format(&video_url), audio };
            let prepared = prepare(&reqwest::Client::new(), &selection, None, &BTreeMap::new()).await.unwrap();
            let Enhanced::Generated { playlist, playlists, sources, .. } = prepared else {
                panic!("indexed split streams must generate playlists");
            };
            assert!(playlist.contains("#EXT-X-STREAM-INF:"));
            assert!(playlist.contains(VIDEO_PLAYLIST_URL));
            assert!(playlist.contains(AUDIO_PLAYLIST_URL));
            assert_eq!(playlists.len(), 2);
            assert!(playlists.iter().all(|document| document.text.contains("#EXT-X-ENDLIST")));
            assert_eq!(sources.len(), 2);
        }

        #[tokio::test]
        async fn a_stream_without_an_index_plays_as_a_plain_file() {
            let url = serve(unindexed_head());
            let prepared = prepare(&reqwest::Client::new(), &Selection::Combined(format(&url)), None, &BTreeMap::new())
                .await
                .unwrap();
            let Enhanced::Passthrough { url: played, mime, headers, .. } = prepared else {
                panic!("an unindexed stream must pass through, not generate playlists");
            };
            assert_eq!(played, url);
            assert_eq!(mime, "video/mp4");
            assert_eq!(headers.len(), 1, "the extractor's headers reach the session");
        }

        #[tokio::test]
        async fn a_playlist_served_at_a_file_url_plays_as_hls() {
            // The extractor called it a file but the URL answers a manifest:
            // the head decides the passthrough shape, not the format tag.
            let url = serve(b"#EXTM3U\n#EXT-X-ENDLIST\n".to_vec());
            let prepared = prepare(&reqwest::Client::new(), &Selection::Combined(format(&url)), None, &BTreeMap::new())
                .await
                .unwrap();
            let Enhanced::Passthrough { url: played, mime, .. } = prepared else {
                panic!("a playlist head must pass through as HLS");
            };
            assert_eq!(played, url);
            assert_eq!(mime, "application/vnd.apple.mpegurl");
        }

        #[tokio::test]
        async fn bytes_that_are_neither_mp4_nor_a_playlist_fail_the_enhancement() {
            // An error page must not be committed under a container MIME.
            let url = serve(b"<html><body>404</body></html>".to_vec());
            let result =
                prepare(&reqwest::Client::new(), &Selection::Combined(format(&url)), None, &BTreeMap::new()).await;
            assert_eq!(result.unwrap_err(), EnhanceError::NoFormat);
        }

        #[tokio::test]
        async fn an_hls_manifest_passes_through_once_it_answers_a_playlist() {
            let url = serve_unranged(b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-ENDLIST\n".to_vec());
            let mut format = format(&url);
            format.delivery = StreamDelivery::Hls;
            format.extension = Some("m3u8".into());
            let prepared =
                prepare(&reqwest::Client::new(), &Selection::Hls(format), None, &BTreeMap::new()).await.unwrap();
            let Enhanced::Passthrough { url: played, mime, .. } = prepared else {
                panic!("an HLS selection must pass through");
            };
            assert_eq!(played, url);
            assert_eq!(mime, "application/vnd.apple.mpegurl");
        }

        #[tokio::test]
        async fn an_hls_candidate_that_is_not_a_playlist_falls_back() {
            let url = serve_unranged(b"not a playlist".to_vec());
            let mut format = format(&url);
            format.delivery = StreamDelivery::Hls;
            let result = prepare(&reqwest::Client::new(), &Selection::Hls(format), None, &BTreeMap::new()).await;
            assert_eq!(result.unwrap_err(), EnhanceError::NoFormat);
        }

        #[tokio::test]
        async fn an_hls_selection_plays_the_variant_then_falls_back_to_the_manifest() {
            // The capability checks validated the variant's own playlist; a
            // master would hand the player variants above them, so the
            // variant URL plays first and the named manifest only covers a
            // variant that does not itself answer a playlist.
            let playlist = || b"#EXTM3U\n#EXT-X-ENDLIST\n".to_vec();
            let (variant, _) = serve_at(IpAddr::V4(Ipv4Addr::LOCALHOST), playlist());
            let manifest = serve_unranged(playlist());
            let mut selected = format(&variant);
            selected.delivery = StreamDelivery::Hls;
            selected.manifest_url = Some(manifest);
            let prepared =
                prepare(&reqwest::Client::new(), &Selection::Hls(selected), None, &BTreeMap::new()).await.unwrap();
            let Enhanced::Passthrough { url: played, .. } = prepared else {
                panic!("an HLS selection must pass through");
            };
            assert_eq!(played, variant, "the selected variant plays before the master");

            let (dead_variant, _) = serve_at(IpAddr::V4(Ipv4Addr::LOCALHOST), b"not a playlist".to_vec());
            let manifest = serve_unranged(playlist());
            let mut fallback = format(&dead_variant);
            fallback.delivery = StreamDelivery::Hls;
            fallback.manifest_url = Some(manifest.clone());
            let prepared =
                prepare(&reqwest::Client::new(), &Selection::Hls(fallback), None, &BTreeMap::new()).await.unwrap();
            let Enhanced::Passthrough { url: played, .. } = prepared else {
                panic!("the manifest fallback must pass through");
            };
            assert_eq!(played, manifest, "a variant that is not a playlist yields to the manifest");
        }

        #[tokio::test]
        async fn an_hls_playlist_with_a_byte_order_mark_still_verifies() {
            let url = serve_unranged("\u{feff}#EXTM3U\n#EXT-X-ENDLIST\n".as_bytes().to_vec());
            let mut format = format(&url);
            format.delivery = StreamDelivery::Hls;
            let prepared =
                prepare(&reqwest::Client::new(), &Selection::Hls(format), None, &BTreeMap::new()).await.unwrap();
            assert!(matches!(prepared, Enhanced::Passthrough { .. }), "a BOM playlist is still a playlist");
        }

        #[tokio::test]
        async fn an_hls_manifest_head_follows_redirects() {
            let url = serve_redirect(b"#EXTM3U\n#EXT-X-ENDLIST\n".to_vec());
            let mut format = format(&url);
            format.delivery = StreamDelivery::Hls;
            let prepared =
                prepare(&reqwest::Client::new(), &Selection::Hls(format), None, &BTreeMap::new()).await.unwrap();
            let Enhanced::Passthrough { url: played, .. } = prepared else {
                panic!("a redirected manifest must still pass through");
            };
            assert_eq!(played, url, "the registered URL stays the extracted one; redirects resolve per fetch");
        }

        #[tokio::test]
        async fn an_unindexed_mov_passes_through_with_its_own_container_mime() {
            let url = serve(unindexed_head());
            let mut format = format(&url);
            format.extension = Some("mov".into());
            let prepared =
                prepare(&reqwest::Client::new(), &Selection::Combined(format), None, &BTreeMap::new()).await.unwrap();
            let Enhanced::Passthrough { mime, .. } = prepared else {
                panic!("an unindexed stream must pass through");
            };
            assert_eq!(mime, "video/quicktime");
        }

        #[tokio::test]
        async fn a_range_ignoring_upstream_still_plays_as_a_file() {
            // A `200` answer cannot back generated fragment offsets, but the
            // proxy passes the file through and the player manages its own
            // requests — the head's `sidx` is simply never used.
            let url = serve_unranged(head());
            let prepared = prepare(&reqwest::Client::new(), &Selection::Combined(format(&url)), None, &BTreeMap::new())
                .await
                .unwrap();
            let Enhanced::Passthrough { mime, .. } = prepared else {
                panic!("a range-ignoring upstream must degrade to passthrough, not fail");
            };
            assert_eq!(mime, "video/mp4");
        }

        #[tokio::test]
        async fn a_range_ignoring_playlist_still_plays_as_hls() {
            let url = serve_unranged(b"#EXTM3U\n#EXT-X-ENDLIST\n".to_vec());
            let prepared = prepare(&reqwest::Client::new(), &Selection::Combined(format(&url)), None, &BTreeMap::new())
                .await
                .unwrap();
            let Enhanced::Passthrough { mime, .. } = prepared else {
                panic!("a range-ignoring playlist must pass through as HLS");
            };
            assert_eq!(mime, "application/vnd.apple.mpegurl");
        }

        #[tokio::test]
        async fn a_head_that_reaches_media_data_stops_after_one_fetch() {
            // ftyp, moov, then an mdat header claiming far more than the head
            // holds: no top-level sidx can still appear, so the growing-prefix
            // loop must not keep asking for bytes it already knows cannot
            // change the answer.
            let mut body = unindexed_head();
            body.extend_from_slice(&0x0100_0000u32.to_be_bytes());
            body.extend_from_slice(b"mdat");
            body.resize(100 * 1024, 0);
            let (url, hits) = serve_at(IpAddr::V4(Ipv4Addr::LOCALHOST), body);
            let prepared = prepare(&reqwest::Client::new(), &Selection::Combined(format(&url)), None, &BTreeMap::new())
                .await
                .unwrap();
            let Enhanced::Passthrough { mime, .. } = prepared else {
                panic!("media data reached before any index must pass through as a file");
            };
            assert_eq!(mime, "video/mp4");
            assert_eq!(hits.load(AtomicOrdering::SeqCst), 1, "the head loop must not refetch a settled answer");
        }

        #[tokio::test]
        async fn a_split_with_an_unindexed_leg_falls_through_to_the_next_shape() {
            // The split's video leg has no index, so its shape cannot prepare;
            // the HLS manifest listed after it still can, and `run` must
            // commit that rather than fail the whole enhancement.
            let Some(lan) = crate::local_ip().and_then(|ip| match ip {
                IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
                _ => None,
            }) else {
                return;
            };
            let (video_url, _) = serve_at(IpAddr::V4(lan), unindexed_head());
            let mut video = format(&video_url);
            video.audio_codec = None;
            let (audio_url, _) = serve_at(IpAddr::V4(lan), head());
            let mut audio = format(&audio_url);
            audio.video_codec = None;
            audio.audio_codec = Some("mp4a.40.2".into());
            audio.extension = Some("m4a".into());
            let (manifest_url, _) = serve_at(IpAddr::V4(lan), b"#EXTM3U\n#EXT-X-ENDLIST\n".to_vec());
            let mut manifest = format(&manifest_url);
            manifest.delivery = StreamDelivery::Hls;
            manifest.extension = Some("m3u8".into());
            manifest.audio_codec = Some("mp4a.40.2".into());
            let extraction = Extraction { title: None, formats: vec![video, audio, manifest] };
            let (proxy, _listener) = Proxy::bind(crate::StreamProxyMode::HlsAndMpegTs).await.unwrap();
            let enhanced = run(
                ExtractionInput::Preloaded(extraction),
                PlayerCapabilities::default(),
                Duration::from_secs(5),
                &proxy,
                "https://media.example.com/watch/1",
                &BTreeMap::new(),
            )
            .await
            .unwrap();
            let Enhanced::Passthrough { mime, .. } = enhanced else {
                panic!("the unindexed split must fall through to the HLS candidate");
            };
            assert_eq!(mime, PLAYLIST_MIME);
        }

        #[tokio::test]
        async fn a_split_source_colliding_with_a_generated_playlist_is_rejected() {
            let mut video = format(VIDEO_PLAYLIST_URL);
            video.audio_codec = None;
            let mut audio = format("https://cdn.example.com/audio.mp4");
            audio.video_codec = None;
            audio.audio_codec = Some("mp4a.40.2".into());
            let result =
                prepare(&reqwest::Client::new(), &Selection::Split { video, audio }, None, &BTreeMap::new()).await;
            assert_eq!(result.unwrap_err(), EnhanceError::NoFormat);
        }

        #[tokio::test]
        async fn a_canonically_equivalent_split_source_colliding_with_a_generated_playlist_is_rejected() {
            let mut video = format("https://GENERATED.INVALID:443/video.m3u8");
            video.audio_codec = None;
            let mut audio = format("https://cdn.example.com/audio.mp4");
            audio.video_codec = None;
            audio.audio_codec = Some("mp4a.40.2".into());
            let result =
                prepare(&reqwest::Client::new(), &Selection::Split { video, audio }, None, &BTreeMap::new()).await;
            assert_eq!(result.unwrap_err(), EnhanceError::NoFormat);
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_process_extractor_runs_the_program_with_the_url_as_one_argument() {
            use std::os::unix::fs::PermissionsExt;

            let script = std::env::temp_dir().join(format!("castable-fake-extractor-{}", uuid::Uuid::new_v4()));
            std::fs::write(
                &script,
                r#"#!/bin/sh
out=""
for arg do
  out="$out<$arg>"
done
printf '{"title":"%s","formats":[]}\n' "$out"
"#,
            )
            .unwrap();
            let mut permissions = std::fs::metadata(&script).unwrap().permissions();
            permissions.set_mode(0o700);
            std::fs::set_permissions(&script, permissions).unwrap();

            let extractor = ProcessExtractor::new(&script, vec!["--cookies".into(), "secret".into()]);
            let extraction = extractor.extract("https://media.example.com/watch/one two").await.unwrap();
            let _ = std::fs::remove_file(&script);
            assert_eq!(
                extraction.title.as_deref(),
                Some("<--cookies><secret><-j><--no-playlist><--no-warnings><--><https://media.example.com/watch/one two>")
            );
            assert!(!format!("{extractor:?}").contains("secret"), "extractor arguments must not leak through Debug");
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_missing_program_is_unavailable() {
            let extractor = ProcessExtractor::new("/nonexistent/castable-extractor", Vec::new());
            assert_eq!(
                extractor.extract("https://media.example.com/watch/1").await,
                Err(EnhanceError::ExtractorUnavailable)
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_slow_extractor_times_out() {
            let extractor = ProcessExtractor::new("/bin/sh", vec!["-c".into(), "sleep 5".into()])
                .with_timeout(Duration::from_millis(50));
            assert_eq!(extractor.extract("https://media.example.com/watch/1").await, Err(EnhanceError::Timeout));
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_failing_program_is_extractor_failed_and_bad_json_is_unparsable() {
            let failing = ProcessExtractor::new("/bin/sh", vec!["-c".into(), "exit 3".into()]);
            assert_eq!(failing.extract("https://media.example.com/watch/1").await, Err(EnhanceError::ExtractorFailed));
            let garbage = ProcessExtractor::new("/bin/sh", vec!["-c".into(), "printf 'not json'".into()]);
            assert_eq!(garbage.extract("https://media.example.com/watch/1").await, Err(EnhanceError::Unparsable));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: serde_json::Value) -> Result<Extraction, EnhanceError> {
        Extraction::parse(&serde_json::to_vec(&value).unwrap())
    }

    fn format(url: &str, video: &str, audio: &str, height: u32, tbr: f64, ext: &str) -> serde_json::Value {
        json!({
            "url": url,
            "vcodec": video,
            "acodec": audio,
            "width": height * 16 / 9,
            "height": height,
            "tbr": tbr,
            "ext": ext
        })
    }

    #[test]
    fn parse_reads_the_fields_the_pipeline_uses_and_ignores_the_rest() {
        let parsed = parse(json!({
            "title": "  Sample Title  ",
            "webpage_url": "https://media.example.com/watch/1",
            "formats": [
                {
                    "url": "https://cdn.example.com/a.mp4",
                    "vcodec": "avc1.640028",
                    "acodec": "mp4a.40.2",
                    "width": 1920,
                    "height": 1080,
                    "tbr": 2500.5,
                    "ext": "mp4",
                    "protocol": "https",
                    "http_headers": {"Referer": "https://media.example.com/watch/1", "Cookie": "secret=1"}
                },
                // An HLS manifest is kept as a passthrough candidate, tagged
                // by its protocol; DASH stays dropped.
                {
                    "url": "https://cdn.example.com/master.m3u8",
                    "protocol": "m3u8_native",
                    "vcodec": "avc1.640028",
                    "height": 1080
                },
                {
                    "url": "https://cdn.example.com/media.mpd",
                    "protocol": "dash",
                    "vcodec": "avc1.640028",
                    "height": 1080
                }
            ]
        }))
        .unwrap();
        assert_eq!(parsed.title.as_deref(), Some("Sample Title"));
        assert_eq!(parsed.formats.len(), 2);
        assert_eq!(parsed.formats[1].delivery, StreamDelivery::Hls);
        let format = &parsed.formats[0];
        assert_eq!(format.url, "https://cdn.example.com/a.mp4");
        assert_eq!(format.delivery, StreamDelivery::File);
        assert_eq!(format.height, Some(1080));
        assert_eq!(format.bandwidth, Some(2_500_500));
        assert_eq!(format.headers.len(), 2);
    }

    #[test]
    fn an_http_protocol_m3u8_url_is_an_hls_candidate() {
        // The canonical extension rule also names a manifest at the query's
        // end, the same rule `MediaDescriptor::format` applies to cast URLs.
        let parsed = parse(json!({
            "formats": [{
                "url": "https://cdn.example.com/get.php?f=stream.m3u8",
                "protocol": "https",
                "vcodec": "avc1.640028",
                "acodec": "mp4a.40.2",
                "height": 1080
            }]
        }))
        .unwrap();
        assert_eq!(parsed.formats[0].delivery, StreamDelivery::Hls);
        assert!(matches!(select(&parsed, &PlayerCapabilities::default()), Some(Selection::Hls(_))));
    }

    #[test]
    fn a_non_http_protocol_is_dropped_even_with_a_playlist_suffix() {
        let parsed = parse(json!({
            "formats": [{
                "url": "https://cdn.example.com/adaptive.m3u8",
                "protocol": "http_dash_segments",
                "vcodec": "avc1.640028",
                "height": 1080
            }]
        }))
        .unwrap();
        assert!(parsed.formats.is_empty());
    }

    #[test]
    fn a_manifest_url_that_is_not_a_direct_url_is_dropped() {
        let parsed = parse(json!({
            "formats": [{
                "url": "https://cdn.example.com/v.m3u8",
                "protocol": "m3u8_native",
                "manifest_url": "/master.m3u8",
                "vcodec": "avc1.640028",
                "acodec": "mp4a.40.2",
                "height": 1080
            }]
        }))
        .unwrap();
        assert_eq!(parsed.formats[0].manifest_url, None);
        // The variant's own URL still plays: a bad manifest_url never sinks it.
        assert!(matches!(select(&parsed, &PlayerCapabilities::default()), Some(Selection::Hls(_))));
    }

    #[test]
    fn parse_rejects_malformed_output_and_accepts_a_top_level_single_format() {
        assert_eq!(Extraction::parse(b"not json"), Err(EnhanceError::Unparsable));
        assert_eq!(Extraction::parse(b"[]"), Err(EnhanceError::Unparsable));
        let single = parse(json!({
            "title": "Single",
            "url": "https://cdn.example.com/single.mp4",
            "vcodec": "avc1.4d401f",
            "acodec": "mp4a.40.2",
            "height": 720,
            "ext": "mp4"
        }))
        .unwrap();
        assert_eq!(single.formats.len(), 1);
        assert_eq!(single.formats[0].url, "https://cdn.example.com/single.mp4");

        let silent = parse(json!({
            "url": "https://cdn.example.com/silent.mp4",
            "vcodec": "avc1.4d401f",
            "acodec": "none",
            "height": 720,
            "ext": "mp4"
        }))
        .unwrap();
        assert_eq!(silent.formats[0].audio_codec, None, "extractor 'none' becomes no audio");
    }

    #[test]
    fn selection_prefers_highest_supported_resolution_and_h264_on_ties() {
        let extraction = parse(json!({
            "formats": [
                format("https://cdn.example.com/av1.mp4", "av01.0.08M.08", "mp4a.40.2", 2160, 9000.0, "mp4"),
                format("https://cdn.example.com/hevc.mp4", "hev1.1.6.L93.B0", "mp4a.40.2", 2160, 8000.0, "mp4"),
                format("https://cdn.example.com/h264-1080.mp4", "avc1.640028", "mp4a.40.2", 1080, 4000.0, "mp4"),
                format("https://cdn.example.com/h264-720.mp4", "avc1.4d401f", "mp4a.40.2", 720, 5000.0, "mp4")
            ]
        }))
        .unwrap();
        // Default capabilities: H.264 up to 1080p.
        let Some(Selection::Combined(chosen)) = select(&extraction, &PlayerCapabilities::default()) else {
            panic!("expected a combined selection");
        };
        assert_eq!(chosen.height, Some(1080));
        assert!(chosen.video_codec.as_deref().unwrap().starts_with("avc1"));

        // With HEVC supported and a higher ceiling, the 2160p HEVC stream
        // wins over the higher-bandwidth AV1 stream the player cannot decode;
        // on an equal height/bandwidth tie H.264 is preferred over HEVC and AV1.
        let caps = PlayerCapabilities { max_height: 2160, h264: true, hevc: true, av1: false };
        let Some(Selection::Combined(chosen)) = select(&extraction, &caps) else {
            panic!("expected a combined selection");
        };
        assert_eq!(chosen.height, Some(2160));
        assert!(chosen.video_codec.as_deref().unwrap().starts_with("hev1"));

        let tied = parse(json!({
            "formats": [
                format("https://cdn.example.com/av1.mp4", "av01.0.08M.08", "mp4a.40.2", 1080, 4000.0, "mp4"),
                format("https://cdn.example.com/hevc.mp4", "hev1.1.6.L93.B0", "mp4a.40.2", 1080, 4000.0, "mp4"),
                format("https://cdn.example.com/h264.mp4", "avc1.640028", "mp4a.40.2", 1080, 4000.0, "mp4")
            ]
        }))
        .unwrap();
        let caps = PlayerCapabilities { max_height: 1080, h264: true, hevc: true, av1: true };
        let Some(Selection::Combined(chosen)) = select(&tied, &caps) else {
            panic!("expected a combined selection");
        };
        assert!(chosen.video_codec.as_deref().unwrap().starts_with("avc1"));
    }

    #[test]
    fn selection_pairs_video_only_with_aac_and_rejects_unsupported_or_wrong_containers() {
        let split = parse(json!({
            "formats": [
                format("https://cdn.example.com/v.mp4", "avc1.640028", "none", 1080, 4000.0, "mp4"),
                format("https://cdn.example.com/a.webm", "none", "opus", 0, 160.0, "webm"),
                format("https://cdn.example.com/a.mp4", "none", "mp4a.40.2", 0, 128.0, "mp4"),
                format("https://cdn.example.com/v.webm", "vp9", "none", 1080, 4000.0, "webm")
            ]
        }))
        .unwrap();
        let Some(Selection::Split { video, audio }) = select(&split, &PlayerCapabilities::default()) else {
            panic!("expected a split selection");
        };
        assert!(video.url.ends_with("/v.mp4"));
        assert!(audio.url.ends_with("/a.mp4"), "AAC MP4 beats opus WebM");

        // A video-only winner with no usable audio cannot be played as split.
        let no_audio = parse(json!({
            "formats": [format("https://cdn.example.com/v.mp4", "avc1.640028", "none", 1080, 4000.0, "mp4")]
        }))
        .unwrap();
        assert_eq!(select(&no_audio, &PlayerCapabilities::default()), None);

        // No H.264/HEVC/AV1 support means no video format is eligible.
        let none = parse(json!({
            "formats": [format("https://cdn.example.com/v.mp4", "avc1.640028", "mp4a.40.2", 1080, 4000.0, "mp4")]
        }))
        .unwrap();
        let caps = PlayerCapabilities { max_height: 1080, h264: false, hevc: false, av1: false };
        assert_eq!(select(&none, &caps), None);
    }

    #[test]
    fn selection_uses_the_best_playable_format_not_the_best_unusable_video() {
        let extraction = parse(json!({
            "formats": [
                format("https://cdn.example.com/1080-video-only.mp4", "avc1.640028", "none", 1080, 5000.0, "mp4"),
                format("https://cdn.example.com/720-aac.mp4", "avc1.4d401f", "mp4a.40.2", 720, 2500.0, "mp4")
            ]
        }))
        .unwrap();
        let Some(Selection::Combined(chosen)) = select(&extraction, &PlayerCapabilities::default()) else {
            panic!("expected the playable combined format");
        };
        assert_eq!(chosen.height, Some(720), "an unusable video-only winner must not sink the load");
    }

    #[test]
    fn a_higher_quality_playable_split_beats_a_lower_combined_file() {
        let extraction = parse(json!({
            "formats": [
                format("https://cdn.example.com/1080-video.mp4", "avc1.640028", "none", 1080, 5000.0, "mp4"),
                format("https://cdn.example.com/audio.mp4", "none", "mp4a.40.2", 0, 128.0, "mp4"),
                format("https://cdn.example.com/720-combined.mp4", "avc1.4d401f", "mp4a.40.2", 720, 2500.0, "mp4")
            ]
        }))
        .unwrap();
        let Some(Selection::Split { video, audio }) = select(&extraction, &PlayerCapabilities::default()) else {
            panic!("expected the playable split pair");
        };
        assert_eq!(video.height, Some(1080));
        assert!(audio.audio_codec.as_deref().is_some_and(|codec| codec.starts_with("mp4a")));
    }

    #[test]
    fn selection_pairs_video_only_with_an_m4a_audio_track() {
        // Extractors report AAC-only streams as `.m4a`; the container is still
        // fragmented MP4, so it must pair with a video-only track.
        let extraction = parse(json!({
            "formats": [
                format("https://cdn.example.com/720-video.mp4", "avc1.4d401f", "none", 720, 2500.0, "mp4"),
                format("https://cdn.example.com/audio.m4a", "none", "mp4a.40.2", 0, 128.0, "m4a"),
                format("https://cdn.example.com/360-combined.mp4", "avc1.42001e", "mp4a.40.2", 360, 900.0, "mp4")
            ]
        }))
        .unwrap();
        let Some(Selection::Split { video, audio }) = select(&extraction, &PlayerCapabilities::default()) else {
            panic!("expected the playable split pair");
        };
        assert_eq!(video.height, Some(720));
        assert!(audio.url.ends_with("/audio.m4a"));
    }

    #[test]
    fn selection_requires_aac_audio() {
        let extraction = parse(json!({
            "formats": [
                format("https://cdn.example.com/1080-opus.mp4", "avc1.640028", "opus", 1080, 5000.0, "mp4"),
                format("https://cdn.example.com/1080-video-only.mp4", "avc1.640028", "none", 1080, 5000.0, "mp4"),
                format("https://cdn.example.com/opus-audio.mp4", "none", "opus", 0, 256.0, "mp4"),
                format("https://cdn.example.com/720-aac.mp4", "avc1.4d401f", "mp4a.40.2", 720, 2500.0, "mp4")
            ]
        }))
        .unwrap();
        let Some(Selection::Combined(chosen)) = select(&extraction, &PlayerCapabilities::default()) else {
            panic!("expected the AAC combined format");
        };
        assert_eq!(chosen.height, Some(720));

        let opus_only = parse(json!({
            "formats": [
                format("https://cdn.example.com/video-only.mp4", "avc1.640028", "none", 1080, 5000.0, "mp4"),
                format("https://cdn.example.com/opus-audio.mp4", "none", "opus", 0, 256.0, "mp4")
            ]
        }))
        .unwrap();
        assert_eq!(select(&opus_only, &PlayerCapabilities::default()), None);
    }

    #[test]
    fn selection_falls_back_to_an_hls_manifest_when_no_file_shape_plays() {
        let extraction = parse(json!({
            "formats": [
                format("https://cdn.example.com/vp9.mp4", "vp9", "none", 1080, 9000.0, "mp4"),
                {
                    "url": "https://cdn.example.com/master.m3u8",
                    "protocol": "m3u8_native",
                    "vcodec": "avc1.640028",
                    "acodec": "mp4a.40.2",
                    "height": 1080,
                    "tbr": 4000.0,
                    "ext": "mp4"
                }
            ]
        }))
        .unwrap();
        let Some(Selection::Hls(format)) = select(&extraction, &PlayerCapabilities::default()) else {
            panic!("expected the HLS passthrough selection");
        };
        assert!(format.url.ends_with("master.m3u8"));
    }

    #[test]
    fn selection_prefers_an_indexable_file_shape_over_hls() {
        let extraction = parse(json!({
            "formats": [
                {
                    "url": "https://cdn.example.com/master.m3u8",
                    "protocol": "m3u8_native",
                    "vcodec": "avc1.640028",
                    "acodec": "mp4a.40.2",
                    "height": 1080,
                    "tbr": 9000.0,
                    "ext": "mp4"
                },
                format("https://cdn.example.com/720.mp4", "avc1.4d401f", "mp4a.40.2", 720, 2500.0, "mp4")
            ]
        }))
        .unwrap();
        let Some(Selection::Combined(chosen)) = select(&extraction, &PlayerCapabilities::default()) else {
            panic!("a playable file shape must beat the manifest fallback");
        };
        assert_eq!(chosen.height, Some(720));
    }

    #[test]
    fn selection_hls_respects_the_height_cap_and_needs_video() {
        let extraction = parse(json!({
            "formats": [
                {
                    "url": "https://cdn.example.com/master.m3u8",
                    "protocol": "m3u8_native",
                    "vcodec": "avc1.640028",
                    "acodec": "mp4a.40.2",
                    "height": 2160,
                    "ext": "mp4"
                },
                {
                    "url": "https://cdn.example.com/audio.m3u8",
                    "protocol": "m3u8_native",
                    "vcodec": "none",
                    "acodec": "mp4a.40.2",
                    "height": 0,
                    "ext": "mp4"
                }
            ]
        }))
        .unwrap();
        assert_eq!(select(&extraction, &PlayerCapabilities::default()), None);
    }

    #[test]
    fn selection_hls_rejects_audio_the_player_cannot_decode() {
        // A manifest has no separate audio leg to pair with: explicit
        // non-AAC audio would reach the player undecodable. Absent audio is
        // only safe when the variant names its master — the master's
        // renditions carry the audio a lone variant playlist would lack.
        let extraction = parse(json!({
            "formats": [
                {
                    "url": "https://cdn.example.com/ac3.m3u8",
                    "protocol": "m3u8_native",
                    "vcodec": "avc1.640028",
                    "acodec": "ac-3",
                    "height": 1080,
                    "ext": "mp4"
                },
                {
                    "url": "https://cdn.example.com/video-only.m3u8",
                    "protocol": "m3u8_native",
                    "manifest_url": "https://cdn.example.com/master.m3u8",
                    "vcodec": "avc1.4d401f",
                    "acodec": "none",
                    "height": 720,
                    "ext": "mp4"
                }
            ]
        }))
        .unwrap();
        let Some(Selection::Hls(format)) = select(&extraction, &PlayerCapabilities::default()) else {
            panic!("the video-only manifest must win over the AC-3 one");
        };
        assert!(format.url.ends_with("video-only.m3u8"));

        let ac3_only = parse(json!({
            "formats": [{
                "url": "https://cdn.example.com/ac3.m3u8",
                "protocol": "m3u8_native",
                "vcodec": "avc1.640028",
                "acodec": "ac-3",
                "height": 1080,
                "ext": "mp4"
            }]
        }))
        .unwrap();
        assert_eq!(select(&ac3_only, &PlayerCapabilities::default()), None);

        // A video-only variant with no master to fall back to would play
        // silent, so it is not a candidate at all.
        let silent_variant = parse(json!({
            "formats": [{
                "url": "https://cdn.example.com/video-only.m3u8",
                "protocol": "m3u8_native",
                "vcodec": "avc1.4d401f",
                "acodec": "none",
                "height": 720,
                "ext": "mp4"
            }]
        }))
        .unwrap();
        assert_eq!(select(&silent_variant, &PlayerCapabilities::default()), None);
    }

    #[test]
    fn selection_rejects_streams_the_cast_host_rule_refuses() {
        let extraction = parse(json!({
            "formats": [format("http://127.0.0.1:9/v.mp4", "avc1.640028", "mp4a.40.2", 1080, 4000.0, "mp4")]
        }))
        .unwrap();
        assert_eq!(select(&extraction, &PlayerCapabilities::default()), None);
    }

    #[test]
    fn a_bounded_player_rejects_a_video_whose_height_is_unknown() {
        let mut unknown =
            format("https://cdn.example.com/unknown.mp4", "avc1.640028", "mp4a.40.2", 1080, 4000.0, "mp4");
        unknown.as_object_mut().unwrap().remove("height");
        let extraction = parse(json!({ "formats": [unknown] })).unwrap();
        assert_eq!(select(&extraction, &PlayerCapabilities::default()), None);

        let uncapped = PlayerCapabilities { max_height: u32::MAX, ..PlayerCapabilities::default() };
        assert!(matches!(select(&extraction, &uncapped), Some(Selection::Combined(_))));
    }

    #[test]
    fn page_links_exclude_direct_files_live_streams_and_non_video_media() {
        use castable_core::{Delivery, MediaDescriptor, MediaKind};

        assert!(is_page_link(&MediaDescriptor::video("https://media.example.com/watch/episode")));
        assert!(!is_page_link(&MediaDescriptor::video("https://media.example.com/movie.mp4")));
        assert!(!is_page_link(&MediaDescriptor::video("https://media.example.com/index.m3u8")));
        assert!(!is_page_link(&MediaDescriptor::from_url_and_mime(
            "https://media.example.com/watch/episode",
            Some("video/mp4".into())
        )));
        let labelled = |mime: &str| {
            MediaDescriptor::from_url_and_mime("https://media.example.com/watch/episode", Some(mime.into()))
        };
        assert!(!is_page_link(&labelled("video/ogg")), "a format without a name here is still a file");
        assert!(is_page_link(&labelled("video/*")), "a wildcard says nothing about the link");
        let mut live = MediaDescriptor::video("https://media.example.com/watch/live");
        live.delivery = Delivery::Live;
        assert!(!is_page_link(&live));
        let mut audio = MediaDescriptor::video("https://media.example.com/watch/track");
        audio.kind = MediaKind::Audio;
        assert!(!is_page_link(&audio));
    }
}
