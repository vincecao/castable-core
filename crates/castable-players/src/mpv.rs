//! The "mpv-ipc" protocol: mpv's JSON IPC socket (mpv, IINA, other mpv front-ends).
//!
//! An external player starts one mpv per cast. An app that embeds libmpv keeps
//! one mpv running, opens its IPC socket (`input-ipc-server`), and for each
//! cast runs [`session_from`] with [`load`] as the first messages: the same
//! events, errors and media info as an external mpv.

use crate::diagnose::{classify, tidy, Tail};
use crate::external::EventSink;
use castable_net::{
    BufferedRange, CastError, ErrorCode, Gen, Handle, MediaDescriptor, MediaInfo, MediaTrack, PlayerCommand,
    PlayerEvent, TrackKind,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedReceiver;
/// A buffered seek the player has not finished confirming.
struct PendingSeek {
    /// The session's id for this seek, echoed in its completion.
    seek: u64,
    /// The IPC request whose reply is awaited.
    request: i64,
    deadline: tokio::time::Instant,
    phase: SeekPhase,
}

#[derive(PartialEq, Eq)]
enum SeekPhase {
    Seeking,
    Restarting,
    Confirming,
    /// The wait ran out: read where the player really is before another seek may start.
    Reconciling,
}

#[derive(Debug, PartialEq)]
enum SeekStep {
    Wait,
    /// Ask the player for `time-pos` (the caller picks the new request ID).
    QueryPosition,
    Finished(Option<Duration>),
}

const SEEK_WAIT: Duration = Duration::from_secs(3);

impl PendingSeek {
    fn new(seek: u64, request: i64) -> Self {
        Self { seek, request, deadline: tokio::time::Instant::now() + SEEK_WAIT, phase: SeekPhase::Seeking }
    }

    /// Feeds one IPC message. The seek and restart events carry no request ID,
    /// so they only count in the order mpv emits them for this seek.
    fn observe(&mut self, msg: &serde_json::Value) -> SeekStep {
        let response = msg["request_id"] == self.request;
        if response && msg["error"] != "success" {
            return SeekStep::Finished(None);
        }
        if response && matches!(self.phase, SeekPhase::Confirming | SeekPhase::Reconciling) {
            return SeekStep::Finished(seconds(&msg["data"]));
        }
        match (msg["event"].as_str(), &self.phase) {
            (Some("seek"), SeekPhase::Seeking) => self.phase = SeekPhase::Restarting,
            (Some("playback-restart"), SeekPhase::Restarting) => {
                self.phase = SeekPhase::Confirming;
                return SeekStep::QueryPosition;
            }
            _ => {}
        }
        SeekStep::Wait
    }

    /// The wait ran out. A late restart may still arrive, so a new seek only
    /// starts once the player's position has been read back.
    fn timed_out(&mut self) -> SeekStep {
        if self.phase == SeekPhase::Reconciling {
            return SeekStep::Finished(None);
        }
        self.phase = SeekPhase::Reconciling;
        SeekStep::QueryPosition
    }
}

fn position_query(request: i64) -> String {
    format!(r#"{{"command":["get_property","time-pos"],"request_id":{request}}}"#)
}

fn seconds(value: &serde_json::Value) -> Option<Duration> {
    Duration::try_from_secs_f64(value.as_f64()?).ok()
}

fn can_seek_buffered(ranges: &[BufferedRange], position: Duration, from: Duration, to: Duration) -> bool {
    (if to > from { to > position } else { to < position })
        && ranges.iter().any(|range| range.contains(position) && range.contains(to))
}

/// The IPC messages for one control.
pub fn encode(ctl: &PlayerCommand) -> Vec<String> {
    let set = |prop: &str, v: &str| format!(r#"{{"command":["set_property","{prop}",{v}]}}"#);
    match ctl {
        PlayerCommand::Play => vec![set("pause", "false")],
        PlayerCommand::Pause => vec![set("pause", "true")],
        PlayerCommand::Stop => vec![set("pause", "true"), r#"{"command":["seek",0,"absolute"]}"#.into()],
        PlayerCommand::Seek { to } => vec![format!(r#"{{"command":["seek",{},"absolute"]}}"#, to.as_secs_f64())],
        PlayerCommand::Close => vec![],               // Stop already paused it
        PlayerCommand::SeekBuffered { .. } => vec![], // handled by the IPC loop, with cache and completion checks
        PlayerCommand::SetVolume { volume: v } => vec![set("volume", &v.to_string())],
        PlayerCommand::SetMuted { muted: m } => vec![set("mute", &m.to_string())],
        PlayerCommand::SetRate { rate } => vec![set("speed", &rate.to_string())],
        PlayerCommand::SelectTrack { kind, id } => {
            let prop = match kind {
                TrackKind::Audio => "aid",
                TrackKind::Video => "vid",
                TrackKind::Subtitle => "sid",
            };
            // None: subtitles off; video back to mpv's own choice.
            let value = match (id, kind) {
                (Some(id), _) => serde_json::Value::String(id.clone()),
                (None, TrackKind::Subtitle) => "no".into(),
                (None, _) => "auto".into(),
            };
            vec![serde_json::json!({ "command": ["set_property", prop, value] }).to_string()]
        }
        PlayerCommand::Load { .. } => vec![], // a load starts a new player instead
    }
}

/// The IPC messages that load `media` into a running mpv, paused (the core
/// says when to play): its request headers and title, then the file. Every
/// option is set on each load, so nothing carries over from the last cast.
pub fn load(media: &MediaDescriptor) -> Vec<String> {
    let set =
        |prop: &str, v: serde_json::Value| serde_json::json!({ "command": ["set_property", prop, v] }).to_string();
    let header = |name: &str| media.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
    let fields: Vec<String> = media
        .headers
        .iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("user-agent") && !k.eq_ignore_ascii_case("referer"))
        .filter(|(k, v)| crate::header_is_safe(k, v))
        .map(|(k, v)| format!("{k}: {v}"))
        .collect();
    vec![
        set("pause", true.into()),
        set("speed", 1.into()),
        // Track choices are options in mpv and would carry over to the next file.
        set("aid", "auto".into()),
        set("vid", "auto".into()),
        set("sid", "auto".into()),
        set("user-agent", header("user-agent").unwrap_or("libmpv").into()),
        set("referrer", header("referer").unwrap_or("").into()),
        set("http-header-fields", fields.into()),
        set("force-media-title", media.title.clone().unwrap_or_default().into()),
        serde_json::json!({ "command": ["loadfile", media.url, "replace"] }).to_string(),
    ]
}

/// Where a player's IPC endpoint lives: a socket in this run's private
/// folder ([`private_dir`]), or a named pipe on Windows; `None` when there's
/// no private folder, and then the player mustn't be controlled over IPC.
/// Remove the socket when the player closes (a killed mpv can't), and the
/// folder when the receiver stops ([`remove_private_dir`]).
pub fn endpoint(session_id: &str) -> Option<PathBuf> {
    if cfg!(windows) {
        Some(PathBuf::from(format!(r"\\.\pipe\castable-{session_id}-{}", uuid::Uuid::new_v4().simple())))
    } else {
        private_dir().map(|dir| dir.join(format!("{session_id}.sock")))
    }
}

#[cfg(unix)]
static PRIVATE_DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

/// A folder only this user can open (0700), made once per run with a random
/// name, so another local user can't guess it, create it first, or put a
/// socket of theirs in it: under `$XDG_RUNTIME_DIR`, else (unset, missing or
/// not ours, as under `su` or cron) the temp folder. `None`, with an error
/// logged, when neither works: never a shared folder instead.
#[cfg(unix)]
pub fn private_dir() -> Option<PathBuf> {
    PRIVATE_DIR
        .get_or_init(|| {
            let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
            make_private_dir(xdg.into_iter().chain([std::env::temp_dir()]))
        })
        .clone()
}

/// The first folder made under `bases`, in order, as [`private_dir`] wants it.
#[cfg(unix)]
fn make_private_dir(bases: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    for base in bases {
        for _ in 0..4 {
            // Short, so socket paths stay under the 104-byte limit.
            let id = uuid::Uuid::new_v4().simple().to_string();
            let dir = base.join(format!("castable-{}", &id[..12]));
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Some(dir),
                // Taken: try another name. Anything else: this base won't do.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    tracing::warn!(target: "player", folder = %base.display(), error = %e, "can't make a private folder here; trying the next");
                    break;
                }
            }
        }
    }
    tracing::error!(target: "player", "no private folder for player sockets (XDG_RUNTIME_DIR and the temp folder both failed): players can't be controlled");
    None
}

#[cfg(not(unix))]
pub fn private_dir() -> Option<PathBuf> {
    None
}

/// Removes this run's private folder and any socket left in it (a player
/// killed mid-cast), if it was made. Call when the receiver stops.
pub fn remove_private_dir() {
    #[cfg(unix)]
    if let Some(Some(dir)) = PRIVATE_DIR.get() {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                if entry.path().extension().is_some_and(|e| e == "sock") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        let _ = std::fs::remove_dir(dir);
    }
}

#[cfg(unix)]
async fn connect(path: &std::path::Path) -> std::io::Result<tokio::net::UnixStream> {
    tokio::net::UnixStream::connect(path).await
}

#[cfg(windows)]
async fn connect(path: &std::path::Path) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    tokio::net::windows::named_pipe::ClientOptions::new().open(path)
}

/// What a session does when its cast is replaced or stopped (its controls close).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnReplace {
    /// An external player started for this cast: ask it to quit. For mpv the
    /// process is killed as well; IINA's window belongs to the IINA app, not to
    /// the `iina-cli` process that is killed, so only this closes it.
    Quit,
    /// An embedded mpv that outlives each cast: leave it running for the next.
    KeepRunning,
}

/// One external player's IPC conversation: sends queued commands (they wait
/// until the endpoint is up, so nothing sent during start-up is lost), turns
/// mpv's events into PlayerEvents, and asks the player to quit when replaced.
pub async fn session(
    gen: Gen,
    endpoint: PathBuf,
    controls: UnboundedReceiver<PlayerCommand>,
    handle: Handle,
    tail: Tail,
) {
    session_with_events(gen, endpoint, controls, Arc::new(move |event| handle.player_event(event)), tail).await
}

pub(crate) async fn session_with_events(
    gen: Gen,
    endpoint: PathBuf,
    controls: UnboundedReceiver<PlayerCommand>,
    emit: EventSink,
    tail: Tail,
) {
    run(gen, endpoint, controls, emit, tail, Vec::new(), OnReplace::Quit).await
}

/// [`session`] for an embedded mpv, sending `first` once the properties are
/// observed (the [`load`] of this cast, so no event of it is missed). The mpv
/// is shared by every cast, so it is never asked to quit. The host owns the
/// event sink so it can reject callbacks from a retired playback attempt.
/// The sink runs inline and must not block. Invalidate the attempt before
/// teardown: an in-flight callback can still be delivered, and a route retry
/// can reuse the same cast generation.
pub async fn session_from(
    gen: Gen,
    endpoint: PathBuf,
    controls: UnboundedReceiver<PlayerCommand>,
    emit: impl Fn(PlayerEvent) + Send + Sync + 'static,
    tail: Tail,
    first: Vec<String>,
) {
    run(gen, endpoint, controls, Arc::new(emit), tail, first, OnReplace::KeepRunning).await
}

async fn run(
    gen: Gen,
    endpoint: PathBuf,
    mut controls: UnboundedReceiver<PlayerCommand>,
    emit: EventSink,
    tail: Tail,
    first: Vec<String>,
    on_replace: OnReplace,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let started = Instant::now();
    let stream = loop {
        match connect(&endpoint).await {
            Ok(s) => break s,
            Err(_) if started.elapsed() < Duration::from_secs(20) => {
                tokio::time::sleep(Duration::from_millis(100)).await
            }
            Err(e) => {
                let error = tail.refine(CastError::with_detail(ErrorCode::PlayerUnresponsive, format!("IPC: {e}")));
                if on_replace == OnReplace::KeepRunning || tail.claim_failure() {
                    emit(PlayerEvent::LoadFailed { gen, error });
                }
                return;
            }
        }
    };
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = BufReader::new(read).lines();
    for (id, name) in [(1, "duration"), (2, "time-pos"), (3, "track-list"), (4, "seekable"), (5, "partially-seekable")]
        .into_iter()
        .chain(INFO_PROPERTIES.iter().copied())
        .chain([(6, "cache-speed")])
    {
        let watch = format!(r#"{{"command":["observe_property",{id},"{name}"]}}"#);
        let _ = write.write_all(format!("{watch}\n").as_bytes()).await;
    }
    for msg in first {
        let _ = write.write_all(format!("{msg}\n").as_bytes()).await;
    }
    let mut info = InfoTracker::default();
    // mpv reports properties one by one, in bursts: report once they settle.
    let mut info_due: Option<tokio::time::Instant> = None;
    let (mut loaded, mut duration, mut last_progress) = (false, None, Instant::now());
    let mut seeking = Seekability::default();
    let mut buffered = Vec::new();
    let mut cache_tick = tokio::time::interval(Duration::from_secs(1));
    cache_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut cache_pending = false;
    let mut pending: Option<PendingSeek> = None;
    let mut next_request = 21_i64;
    let mut position = None;
    // Only a demuxer that reports seekable=false guarantees a cache-only seek on a miss.
    loop {
        tokio::select! {
            _ = cache_tick.tick(), if on_replace == OnReplace::KeepRunning && seeking.seekable == Some(false) && !cache_pending => {
                cache_pending = true;
                let _ = write.write_all(b"{\"command\":[\"get_property\",\"demuxer-cache-state\"],\"request_id\":20}\n").await;
            }
            () = async { tokio::time::sleep_until(pending.as_ref().unwrap().deadline).await }, if pending.is_some() => {
                let seek = pending.as_mut().unwrap();
                match seek.timed_out() {
                    SeekStep::QueryPosition => {
                        seek.request = next_request;
                        next_request += 1;
                        seek.deadline = tokio::time::Instant::now() + Duration::from_secs(1);
                        if write.write_all(format!("{}\n", position_query(seek.request)).as_bytes()).await.is_err() {
                            let seek = pending.take().unwrap().seek;
                            emit(PlayerEvent::BufferedSeekFinished { gen, id: seek, position: None });
                        }
                    }
                    _ => {
                        let seek = pending.take().unwrap().seek;
                        emit(PlayerEvent::BufferedSeekFinished { gen, id: seek, position: None });
                    }
                }
            }
            () = async { tokio::time::sleep_until(info_due.unwrap_or_else(tokio::time::Instant::now)).await }, if info_due.is_some() => {
                info_due = None;
                if let Some(report) = info.take_notable() {
                    emit(PlayerEvent::Info { gen, info: Box::new(report) });
                }
            }
            ctl = controls.recv() => match ctl {
                Some(PlayerCommand::SeekBuffered { id: seek, from, to }) => {
                    if pending.is_none() && on_replace == OnReplace::KeepRunning && seeking.seekable == Some(false)
                        && position.is_some_and(|position| can_seek_buffered(&buffered, position, from, to))
                    {
                        let request = next_request;
                        next_request += 1;
                        let command = format!(r#"{{"command":["seek",{},"absolute"],"request_id":{request}}}"#, to.as_secs_f64());
                        if write.write_all(format!("{command}\n").as_bytes()).await.is_ok() {
                            pending = Some(PendingSeek::new(seek, request));
                            continue;
                        }
                    }
                    emit(PlayerEvent::BufferedSeekFinished { gen, id: seek, position: None });
                }
                Some(ctl) => {
                    if matches!(ctl, PlayerCommand::Stop) {
                        pending = None;
                    }
                    for msg in encode(&ctl) {
                        let _ = write.write_all(format!("{msg}\n").as_bytes()).await;
                    }
                }
                // A new load or a stop replaced this one (see OnReplace).
                None => {
                    if on_replace == OnReplace::Quit {
                        let _ = write.write_all(format!("{QUIT}\n").as_bytes()).await;
                        let _ = write.flush().await;
                    }
                    return;
                }
            },
            line = lines.next_line() => {
                let Ok(Some(line)) = line else {
                    // The player went away (its window closed, or it quit): that is
                    // the close, whether the player was started for this cast or
                    // is an embedded one shared by every cast (its process may
                    // have exited long ago: iina-cli does at once). But not when
                    // the controls are already closed: then we are tearing this
                    // session down (a new load, a stop), and the EOF is ours —
                    // `close` drops the controls first, then kills the process,
                    // so by the time its socket ends the channel is closed.
                    // A stale one is dropped by gen.
                    if !controls.is_closed() {
                        emit(PlayerEvent::Closed { gen });
                    }
                    return;
                };
                let Ok(mut msg) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
                if missed_load(&msg, on_replace, loaded) {
                    msg = serde_json::json!({ "event": "file-loaded" });
                }
                let event = msg["event"].as_str();
                if matches!(event, Some("start-file" | "end-file")) {
                    position = None;
                    if let Some(seek) = pending.take() {
                        emit(PlayerEvent::BufferedSeekFinished { gen, id: seek.seek, position: None });
                    }
                }
                if event == Some("property-change") && msg["name"] == "time-pos" {
                    position = seconds(&msg["data"]);
                }
                if event == Some("file-loaded") {
                    // mpv may have reported these before the load and doesn't repeat an unchanged value.
                    for (request, name) in SEEKABILITY_QUERIES {
                        let query = format!(r#"{{"command":["get_property","{name}"],"request_id":{request}}}"#);
                        let _ = write.write_all(format!("{query}\n").as_bytes()).await;
                    }
                }
                if let Some(seekable) = seeking.observe(&msg) {
                    emit(PlayerEvent::Seekability { gen, seekable });
                }
                if msg["request_id"] == 20 {
                    cache_pending = false;
                    if seeking.seekable == Some(false) {
                        let ranges = buffered_ranges(&msg["data"]["seekable-ranges"]);
                        if ranges != buffered {
                            buffered.clone_from(&ranges);
                            emit(PlayerEvent::BufferedSeekRanges { gen, ranges });
                        }
                    }
                    continue;
                }
                if seeking.seekable != Some(false) && !buffered.is_empty() {
                    buffered.clear();
                    emit(PlayerEvent::BufferedSeekRanges { gen, ranges: Vec::new() });
                }
                if let Some(seek) = &mut pending {
                    let mut step = seek.observe(&msg);
                    if step == SeekStep::QueryPosition {
                        // Separate request ID from the seek command's own acknowledgement.
                        seek.request = next_request;
                        next_request += 1;
                        if write.write_all(format!("{}\n", position_query(seek.request)).as_bytes()).await.is_err() {
                            step = SeekStep::Finished(None);
                        }
                    }
                    if let SeekStep::Finished(confirmed) = step {
                        let seek = pending.take().unwrap().seek;
                        if let Some(confirmed) = confirmed {
                            position = Some(confirmed);
                            last_progress = Instant::now();
                        }
                        emit(PlayerEvent::BufferedSeekFinished { gen, id: seek, position: confirmed });
                    }
                }
                // Don't replace a pending target with a throttled pre-seek position.
                if pending.is_some() && event == Some("property-change") && msg["name"] == "time-pos" {
                    continue;
                }
                if info.observe(&msg) {
                    info_due = Some(tokio::time::Instant::now() + INFO_SETTLE);
                    continue;
                }
                match read_event(gen, &msg, on_replace, &mut loaded, &mut duration, &mut last_progress) {
                    // mpv says only "loading failed"; its output usually says why.
                    Some(PlayerEvent::LoadFailed { gen, error }) => {
                        if on_replace == OnReplace::KeepRunning || tail.claim_failure() {
                            tokio::time::sleep(Duration::from_millis(150)).await;
                            emit(PlayerEvent::LoadFailed { gen, error: tail.refine(error) });
                        }
                    }
                    Some(PlayerEvent::Closed { .. }) if controls.is_closed() => {}
                    Some(event) => emit(event),
                    None => {}
                }
            }
        }
    }
}

/// Asks mpv (or an mpv front-end such as IINA) to close.
pub const QUIT: &str = r#"{"command":["quit"]}"#;

/// mpv properties that describe the media, observed with ids from 10.
const INFO_PROPERTIES: &[(u32, &str)] = &[
    (10, "video-params"),
    (11, "video-format"),
    (12, "container-fps"),
    (13, "video-bitrate"),
    (14, "audio-codec-name"),
    (15, "audio-params"),
    (16, "audio-bitrate"),
    (17, "file-format"),
    (18, "hwdec-current"),
    (19, "hls-bitrate"),
];

/// How long mpv's property burst may last before the info is reported.
const INFO_SETTLE: Duration = Duration::from_millis(400);

/// Builds a [`MediaInfo`] from mpv's property changes and says when it's
/// worth reporting (see `MediaInfo::differs_notably`).
#[derive(Default)]
struct InfoTracker {
    now: MediaInfo,
    reported: MediaInfo,
}

impl InfoTracker {
    /// Takes in `msg` if it's a media property; true if it was one.
    fn observe(&mut self, msg: &serde_json::Value) -> bool {
        let name = match (msg["event"].as_str(), msg["name"].as_str()) {
            (Some("property-change"), Some(n)) if INFO_PROPERTIES.iter().any(|(_, p)| *p == n) => n,
            _ => return false,
        };
        let d = &msg["data"];
        let text = || d.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        let bps = || d.as_f64().filter(|b| *b > 0.0).map(|b| b as u64);
        let video = self.now.video.get_or_insert_with(Default::default);
        match name {
            "video-params" => {
                video.width = d["w"].as_u64().map(|w| w as u32);
                video.height = d["h"].as_u64().map(|h| h as u32);
                video.pixel_format = d["pixelformat"].as_str().map(str::to_owned);
                video.hdr = match d["gamma"].as_str() {
                    Some("pq") => Some("HDR10".into()),
                    Some("hlg") => Some("HLG".into()),
                    _ => None,
                };
            }
            "video-format" => video.codec = text(),
            "container-fps" => video.fps = d.as_f64().filter(|f| *f > 0.0),
            "video-bitrate" => video.bitrate_bps = bps(),
            "file-format" => self.now.container = text().map(|f| container(&f)),
            // "no": FFmpeg decodes in software.
            "hwdec-current" => self.now.decoder = text().map(|h| if h == "no" { "software".into() } else { h }),
            "hls-bitrate" => self.now.bitrate_bps = bps(),
            _ => {
                let audio = self.now.audio.get_or_insert_with(Default::default);
                match name {
                    "audio-codec-name" => audio.codec = text(),
                    "audio-params" => {
                        audio.sample_rate_hz = d["samplerate"].as_u64().map(|r| r as u32);
                        audio.channels = d["channel-count"].as_u64().map(|c| c as u16);
                    }
                    "audio-bitrate" => audio.bitrate_bps = bps(),
                    _ => {}
                }
            }
        }
        if self.now.video.as_ref().is_some_and(|v| *v == Default::default()) {
            self.now.video = None;
        }
        true
    }

    /// The info, if it changed notably since the last report.
    fn take_notable(&mut self) -> Option<MediaInfo> {
        if !self.now.differs_notably(&self.reported) {
            return None;
        }
        self.reported = self.now.clone();
        Some(self.now.clone())
    }
}

/// mpv's demuxer list ("hls,applehttp", "mov,mp4,m4a,3gp,3g2,mj2") to one name.
fn container(file_format: &str) -> String {
    let names: Vec<&str> = file_format.split(',').collect();
    let has = |n: &str| names.contains(&n);
    if has("hls") || has("applehttp") {
        "hls".into()
    } else if has("dash") {
        "dash".into()
    } else if has("mp4") || has("mov") {
        "mp4".into()
    } else if has("matroska") || has("webm") {
        "matroska".into()
    } else {
        names.first().copied().unwrap_or(file_format).to_owned()
    }
}

/// mpv's `track-list` as the core's tracks (its ids are what `aid`/`vid`/`sid` take).
fn tracks(list: &[serde_json::Value]) -> Vec<MediaTrack> {
    list.iter()
        .filter_map(|t| {
            let kind = match t["type"].as_str()? {
                "audio" => TrackKind::Audio,
                "video" if !t["albumart"].as_bool().unwrap_or(false) => TrackKind::Video,
                "sub" => TrackKind::Subtitle,
                _ => return None,
            };
            let text = |k: &str| t[k].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
            let num = |k: &str| t[k].as_u64().filter(|n| *n > 0);
            Some(MediaTrack {
                id: t["id"].as_i64()?.to_string(),
                kind,
                label: text("title"),
                lang: text("lang"),
                codec: text("codec"),
                width: num("demux-w").map(|n| n as u32),
                height: num("demux-h").map(|n| n as u32),
                bitrate_bps: num("demux-bitrate").or_else(|| num("hls-bitrate")),
                channels: num("demux-channel-count").map(|n| n as u32),
                selected: t["selected"].as_bool().unwrap_or(false),
            })
        })
        .collect()
}

/// Asked once a file has loaded, by request ID; the answers feed [`Seekability`].
const SEEKABILITY_QUERIES: [(i64, &str); 2] = [(7, "seekable"), (8, "partially-seekable")];

/// Whether the loaded file supports an absolute seek, from mpv's `seekable` and `partially-seekable`.
#[derive(Default)]
struct Seekability {
    /// A shared mpv replays the previous file's values when we start observing, so
    /// only what it says after this file's `file-loaded` describes this cast.
    loaded: bool,
    seekable: Option<bool>,
    cache_only: Option<bool>,
    reported: Option<bool>,
}

impl Seekability {
    fn observe(&mut self, msg: &serde_json::Value) -> Option<bool> {
        let name = match msg["event"].as_str() {
            Some("file-loaded") => {
                *self = Self { loaded: true, ..Self::default() };
                return None;
            }
            Some("end-file") => {
                *self = Self::default();
                return None;
            }
            Some("property-change") if self.loaded => msg["name"].as_str()?,
            None if self.loaded && msg["error"] == "success" => {
                SEEKABILITY_QUERIES.iter().find(|(request, _)| msg["request_id"] == *request)?.1
            }
            _ => return None,
        };
        match name {
            "seekable" => self.seekable = msg["data"].as_bool(),
            "partially-seekable" => self.cache_only = msg["data"].as_bool(),
            _ => return None,
        }
        // mpv also marks a cache-only stream as seekable; it has no full timeline.
        let full = match (self.seekable, self.cache_only) {
            (Some(false), _) | (_, Some(true)) => false,
            (Some(true), Some(false)) => true,
            _ => return None,
        };
        (self.reported.replace(full) != Some(full)).then_some(full)
    }
}

fn buffered_ranges(value: &serde_json::Value) -> Vec<BufferedRange> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|range| {
            let start = Duration::try_from_secs_f64(range["start"].as_f64()?).ok()?;
            let end = Duration::try_from_secs_f64(range["end"].as_f64()?).ok()?;
            (start < end).then_some(BufferedRange { start, end })
        })
        .collect()
}

/// An external mpv gets the URL on its command line, so the file can load
/// before we connect, and mpv replays no `file-loaded` to a late client. It
/// still reports the properties we observe, and a position exists only once a
/// file has loaded. Not for an embedded mpv: its position may be the previous
/// cast's, and its load is sent after we observe.
fn missed_load(msg: &serde_json::Value, on_replace: OnReplace, loaded: bool) -> bool {
    !loaded
        && on_replace == OnReplace::Quit
        && msg["event"] == "property-change"
        && msg["name"] == "time-pos"
        && msg["data"].is_number()
}

/// Turns one mpv message into an event, if it is one.
fn read_event(
    gen: Gen,
    msg: &serde_json::Value,
    on_replace: OnReplace,
    loaded: &mut bool,
    duration: &mut Option<Duration>,
    last_progress: &mut Instant,
) -> Option<PlayerEvent> {
    let secs = seconds;
    match (msg["event"].as_str(), msg["name"].as_str()) {
        (Some("file-loaded"), _) => {
            *loaded = true;
            Some(PlayerEvent::Loaded { gen, duration: *duration })
        }
        (Some("property-change"), Some("duration")) => {
            *duration = secs(&msg["data"]);
            None
        }
        (Some("property-change"), Some("time-pos")) if *loaded && last_progress.elapsed() >= Duration::from_secs(1) => {
            let position = secs(&msg["data"])?;
            *last_progress = Instant::now();
            Some(PlayerEvent::Progress { gen, position, duration: *duration })
        }
        (Some("property-change"), Some("cache-speed")) if *loaded => {
            let bps = msg["data"].as_u64().and_then(|bytes| bytes.checked_mul(8));
            Some(PlayerEvent::DownloadSpeed { gen, bps })
        }
        (Some("property-change"), Some("track-list")) => {
            Some(PlayerEvent::Tracks { gen, tracks: tracks(msg["data"].as_array()?) })
        }
        (Some("end-file"), _) => match msg["reason"].as_str() {
            Some("eof") => Some(PlayerEvent::Ended { gen }),
            Some("quit") => Some(PlayerEvent::Closed { gen }),
            // Replacing old media in a shared player can emit stop before the current file loads.
            Some("stop") if *loaded || on_replace == OnReplace::Quit => Some(PlayerEvent::Closed { gen }),
            Some("error") => {
                let said = msg["file_error"].as_str().unwrap_or_default();
                let code = classify(said).unwrap_or(ErrorCode::MediaLoadFailed);
                Some(PlayerEvent::LoadFailed { gen, error: CastError::with_detail(code, tidy(said)) })
            }
            _ => None, // stopped or replaced by us
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn media_info_comes_from_properties() {
        let mut t = InfoTracker::default();
        let p = |name: &str, data: serde_json::Value| json!({"event":"property-change","name":name,"data":data});
        // A burst of properties is one report.
        for (name, data) in [
            ("video-params", json!({"w":1920,"h":1080,"pixelformat":"yuv420p","gamma":"bt.1886"})),
            ("video-format", json!("h264")),
            ("audio-params", json!({"samplerate":48000,"channel-count":2})),
            ("audio-codec-name", json!("aac")),
            ("file-format", json!("hls,applehttp")),
            ("hls-bitrate", json!(5_200_000.0)),
        ] {
            assert!(t.observe(&p(name, data)));
        }
        let i = t.take_notable().unwrap();
        assert_eq!((i.resolution_label().as_deref(), i.container.as_deref()), (Some("1080p"), Some("hls")));
        assert_eq!(t.take_notable(), None, "nothing new");
        t.observe(&p("hls-bitrate", json!(5_300_000.0)));
        assert_eq!(t.take_notable(), None, "a wobble isn't reported");
        assert_eq!(t.now.summary(), "1080p · 1920×1080 · H.264 · 5.3 Mb/s | AAC · 48 kHz · stereo");
        assert!(!t.observe(&p("time-pos", json!(3.0))));
    }

    #[test]
    fn tracks_come_from_the_track_list() {
        let (mut loaded, mut duration, mut last) = (true, None, Instant::now());
        let list = json!([
            {"id":1,"type":"video","codec":"hevc","demux-w":1920,"demux-h":1080,"selected":true},
            {"id":1,"type":"audio","lang":"eng","title":"English","codec":"aac","demux-channel-count":6,"selected":true},
            {"id":2,"type":"audio","lang":"fre","codec":"ac3","demux-channel-count":2,"selected":false},
            {"id":1,"type":"sub","lang":"eng","codec":"subrip","selected":false},
            {"id":2,"type":"video","albumart":true,"codec":"mjpeg"}
        ]);
        let msg = json!({"event":"property-change","name":"track-list","data":list});
        let Some(PlayerEvent::Tracks { tracks, .. }) =
            read_event(Gen(1), &msg, OnReplace::Quit, &mut loaded, &mut duration, &mut last)
        else {
            panic!("no tracks event")
        };
        let summary: Vec<_> = tracks.iter().map(|t| (t.kind, t.id.as_str(), t.selected)).collect();
        assert_eq!(
            summary,
            [
                (TrackKind::Video, "1", true),
                (TrackKind::Audio, "1", true),
                (TrackKind::Audio, "2", false),
                (TrackKind::Subtitle, "1", false)
            ]
        );
        assert_eq!(
            (tracks[0].height, tracks[1].channels, tracks[1].label.as_deref()),
            (Some(1080), Some(6), Some("English"))
        );
    }

    #[test]
    fn speed_and_tracks_are_properties() {
        assert_eq!(encode(&PlayerCommand::SetRate { rate: 1.5 }), [r#"{"command":["set_property","speed",1.5]}"#]);
        let audio = PlayerCommand::SelectTrack { kind: TrackKind::Audio, id: Some("2".into()) };
        assert_eq!(encode(&audio), [r#"{"command":["set_property","aid","2"]}"#]);
        let subs_off = PlayerCommand::SelectTrack { kind: TrackKind::Subtitle, id: None };
        assert_eq!(encode(&subs_off), [r#"{"command":["set_property","sid","no"]}"#]);
    }

    #[test]
    fn a_cache_only_stream_is_not_fully_seekable() {
        let mut seeking = Seekability::default();
        let mut feed = |msg: serde_json::Value| seeking.observe(&msg);
        let change = |name, data| json!({"event":"property-change","name":name,"data":data});
        // The previous cast's values, replayed when a shared mpv is observed again.
        assert_eq!(feed(change("seekable", false)), None);
        assert_eq!(feed(json!({"event":"file-loaded"})), None);
        assert_eq!(feed(change("seekable", false)), Some(false));
        assert_eq!(feed(change("partially-seekable", true)), None);
        assert_eq!(feed(change("seekable", true)), None);
        assert_eq!(feed(change("partially-seekable", false)), Some(true));
        // The next file starts clean: a stale `false` from before its load is ignored.
        assert_eq!(feed(json!({"event":"end-file","reason":"stop"})), None);
        assert_eq!(feed(change("seekable", false)), None);
    }

    #[test]
    fn cache_speed_reports_bits_per_second_for_the_loaded_file_only() {
        let (mut loaded, mut duration, mut last) = (false, None, Instant::now());
        let mut feed = |msg| read_event(Gen(1), &msg, OnReplace::KeepRunning, &mut loaded, &mut duration, &mut last);
        let change = |data| json!({"event": "property-change", "name": "cache-speed", "data": data});
        assert_eq!(feed(change(json!(100_000))), None);
        feed(json!({"event": "file-loaded"}));
        for (data, bps) in [(json!(100_000), Some(800_000)), (json!(0), Some(0)), (json!(null), None)] {
            assert_eq!(feed(change(data)), Some(PlayerEvent::DownloadSpeed { gen: Gen(1), bps }));
        }
    }

    #[test]
    fn buffered_ranges_keep_separate_valid_intervals() {
        let ranges = buffered_ranges(&json!([
            {"start": 0.25, "end": 2.5},
            {"start": 10, "end": 11},
            {"start": -1, "end": 1},
            {"start": 3, "end": 2},
            {"start": 5}
        ]));
        assert_eq!(
            ranges,
            [
                BufferedRange { start: Duration::from_millis(250), end: Duration::from_millis(2500) },
                BufferedRange { start: Duration::from_secs(10), end: Duration::from_secs(11) },
            ]
        );
    }

    #[test]
    fn events_follow_mpv() {
        let (mut loaded, mut duration, mut last) = (false, None, Instant::now() - Duration::from_secs(5));
        let mut read = |m| read_event(Gen(1), &m, OnReplace::Quit, &mut loaded, &mut duration, &mut last);
        assert_eq!(read(json!({"event":"property-change","name":"duration","data":6835.0})), None);
        assert_eq!(
            read(json!({"event":"file-loaded"})),
            Some(PlayerEvent::Loaded { gen: Gen(1), duration: Some(Duration::from_secs(6835)) })
        );
        assert!(matches!(
            read(json!({"event":"property-change","name":"time-pos","data":30.0})),
            Some(PlayerEvent::Progress { .. })
        ));
        assert_eq!(read(json!({"event":"property-change","name":"time-pos","data":28.0})), None);
        assert_eq!(read(json!({"event":"end-file","reason":"eof"})), Some(PlayerEvent::Ended { gen: Gen(1) }));
        assert_eq!(
            read(json!({"event":"end-file","reason":"error","file_error":"loading failed"})),
            Some(PlayerEvent::LoadFailed {
                gen: Gen(1),
                error: CastError::with_detail(ErrorCode::MediaLoadFailed, "loading failed"),
            })
        );
    }

    /// An embedded mpv's first position may be the previous cast's.
    #[test]
    fn only_an_external_mpvs_position_counts_as_a_missed_load() {
        let position = json!({"event": "property-change", "name": "time-pos", "data": 0.5});
        assert!(missed_load(&position, OnReplace::Quit, false));
        assert!(!missed_load(&position, OnReplace::KeepRunning, false));
        assert!(!missed_load(&position, OnReplace::Quit, true), "already loaded");
    }

    /// What mpv sends a client that connects after the file loaded: the current
    /// values, in the order observed, and no `file-loaded`.
    #[cfg(unix)]
    #[tokio::test]
    async fn late_attach_still_reports_the_load() {
        use tokio::io::AsyncWriteExt;
        let socket = endpoint("late-attach").unwrap();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let (_controls, controls_rx) = tokio::sync::mpsc::unbounded_channel();
        let emit: EventSink = Arc::new(move |event| drop(events.send(event)));
        let session = tokio::spawn(session_with_events(Gen(1), socket.clone(), controls_rx, emit, Tail::default()));
        let (mut mpv, _) = listener.accept().await.unwrap();
        for (name, data) in [
            ("duration", json!(90.0)),
            ("time-pos", json!(0.5)),
            ("seekable", json!(true)),
            ("partially-seekable", json!(false)),
        ] {
            let line = json!({"event": "property-change", "name": name, "data": data});
            mpv.write_all(format!("{line}\n").as_bytes()).await.unwrap();
        }
        let mut next = async || tokio::time::timeout(Duration::from_secs(5), seen.recv()).await.unwrap().unwrap();
        assert_eq!(next().await, PlayerEvent::Loaded { gen: Gen(1), duration: Some(Duration::from_secs(90)) });
        assert_eq!(next().await, PlayerEvent::Seekability { gen: Gen(1), seekable: true });
        session.abort();
        let _ = std::fs::remove_file(socket);
    }

    /// mpv can report what it knows of a file before `file-loaded`, and doesn't repeat it after.
    #[cfg(unix)]
    #[tokio::test]
    async fn seekability_reported_before_the_load_is_kept() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        for (seekable, cache_only, full) in [(false, false, false), (true, true, false), (true, false, true)] {
            let socket = endpoint(&format!("early-{seekable}-{cache_only}")).unwrap();
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
            let (_controls, controls_rx) = tokio::sync::mpsc::unbounded_channel();
            let emit: EventSink = Arc::new(move |event| drop(events.send(event)));
            let session = tokio::spawn(session_with_events(Gen(1), socket.clone(), controls_rx, emit, Tail::default()));
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut mpv) = stream.into_split();
            tokio::spawn(async move {
                for (name, data) in [("seekable", seekable), ("partially-seekable", cache_only)] {
                    let line = json!({"event": "property-change", "name": name, "data": data});
                    mpv.write_all(format!("{line}\n").as_bytes()).await.unwrap();
                }
                mpv.write_all(b"{\"event\":\"file-loaded\"}\n").await.unwrap();
                // Then only answers, as mpv does.
                let mut asked = BufReader::new(read).lines();
                while let Ok(Some(line)) = asked.next_line().await {
                    let line: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let data = match line["command"][1].as_str() {
                        Some("seekable") => seekable,
                        Some("partially-seekable") => cache_only,
                        _ => continue,
                    };
                    let reply = json!({"request_id": line["request_id"], "error": "success", "data": data});
                    mpv.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                }
            });
            let mut next = async || tokio::time::timeout(Duration::from_secs(5), seen.recv()).await.unwrap().unwrap();
            assert_eq!(next().await, PlayerEvent::Loaded { gen: Gen(1), duration: None });
            assert_eq!(next().await, PlayerEvent::Seekability { gen: Gen(1), seekable: full });
            session.abort();
            let _ = std::fs::remove_file(socket);
        }
    }

    #[cfg(unix)]
    #[test]
    fn sockets_go_in_a_private_folder() {
        use std::os::unix::fs::PermissionsExt;
        let socket = endpoint("1-1").unwrap();
        let dir = socket.parent().unwrap();
        assert_eq!(std::fs::metadata(dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(endpoint("1-2").unwrap().parent(), Some(dir), "one folder per run");
        assert!(socket.as_os_str().len() < 104, "{}", socket.display());
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_runtime_folder_falls_back_and_none_works_is_refused() {
        let missing = std::env::temp_dir().join("castable-test-no-such-folder").join("deeper");
        let dir = make_private_dir([missing.clone(), std::env::temp_dir()]).expect("falls back to the temp folder");
        assert_eq!(dir.parent(), Some(std::env::temp_dir().as_path()));
        std::fs::remove_dir(&dir).unwrap();
        assert_eq!(make_private_dir([missing]), None, "never a shared folder instead");
    }

    #[test]
    fn a_load_sets_every_option_then_opens_the_file_paused() {
        let mut media = MediaDescriptor::from_url_and_mime("https://media.example.com/e1.m3u8", None);
        media.title = Some("Episode 1".into());
        media.headers.insert("Referer".into(), "https://media.example.com/".into());
        media.headers.insert("X-Token".into(), "abc".into());
        let msgs: Vec<serde_json::Value> = load(&media).iter().map(|m| serde_json::from_str(m).unwrap()).collect();
        assert_eq!(msgs[0], json!({"command":["set_property","pause",true]}));
        assert_eq!(msgs[1], json!({"command":["set_property","speed",1]}));
        // Track choices are reset, so the last cast's subtitles-off or audio track 2 doesn't carry over.
        assert_eq!(
            msgs[2..5],
            [
                json!({"command":["set_property","aid","auto"]}),
                json!({"command":["set_property","vid","auto"]}),
                json!({"command":["set_property","sid","auto"]})
            ]
        );
        assert_eq!(msgs[5], json!({"command":["set_property","user-agent","libmpv"]}));
        assert_eq!(msgs[6], json!({"command":["set_property","referrer","https://media.example.com/"]}));
        assert_eq!(msgs[7], json!({"command":["set_property","http-header-fields",["X-Token: abc"]]}));
        assert_eq!(msgs[8], json!({"command":["set_property","force-media-title","Episode 1"]}));
        assert_eq!(msgs[9], json!({"command":["loadfile","https://media.example.com/e1.m3u8","replace"]}));
    }

    #[test]
    fn a_window_closed_in_the_player_is_its_close() {
        let mut loaded = false;
        let mut duration = None;
        let mut last = Instant::now();
        let mut read = |msg, mode| read_event(Gen(1), &msg, mode, &mut loaded, &mut duration, &mut last);
        let stop = json!({"event":"end-file","reason":"stop"});
        assert!(matches!(read(stop.clone(), OnReplace::Quit), Some(PlayerEvent::Closed { .. })));
        assert!(read(stop.clone(), OnReplace::KeepRunning).is_none(), "replacing media in a shared player");
        assert!(matches!(
            read(json!({"event":"end-file","reason":"quit"}), OnReplace::KeepRunning),
            Some(PlayerEvent::Closed { .. })
        ));
        read(json!({"event":"file-loaded"}), OnReplace::KeepRunning);
        assert!(matches!(read(stop, OnReplace::KeepRunning), Some(PlayerEvent::Closed { .. })));
    }

    #[test]
    fn stop_pauses_and_rewinds() {
        assert_eq!(encode(&PlayerCommand::Stop).len(), 2);
        assert_eq!(
            encode(&PlayerCommand::Seek { to: Duration::from_millis(1500) }),
            [r#"{"command":["seek",1.5,"absolute"]}"#]
        );
    }
}

#[cfg(test)]
mod buffered_seek_tests {
    use super::*;
    use serde_json::json;

    fn event(name: &str) -> serde_json::Value {
        json!({"event": name})
    }

    fn reply(request: i64, data: f64) -> serde_json::Value {
        json!({"request_id": request, "error": "success", "data": data})
    }

    #[test]
    fn a_seek_finishes_with_the_position_read_after_the_restart() {
        let mut seek = PendingSeek::new(7, 21);
        assert_eq!(seek.observe(&json!({"request_id": 21, "error": "success"})), SeekStep::Wait);
        assert_eq!(seek.observe(&event("playback-restart")), SeekStep::Wait, "a restart before the seek is not ours");
        assert_eq!(seek.observe(&event("seek")), SeekStep::Wait);
        assert_eq!(seek.observe(&event("playback-restart")), SeekStep::QueryPosition);
        seek.request = 22;
        assert_eq!(seek.observe(&reply(21, 1.0)), SeekStep::Wait, "the seek's own acknowledgement is not a position");
        assert_eq!(seek.observe(&reply(22, 4.0)), SeekStep::Finished(Some(Duration::from_secs(4))));
    }

    #[test]
    fn a_timeout_reads_the_real_position_before_another_seek_may_start() {
        let mut seek = PendingSeek::new(7, 21);
        seek.observe(&event("seek"));
        assert_eq!(seek.timed_out(), SeekStep::QueryPosition);
        seek.request = 22;
        // A late restart from the abandoned seek changes nothing.
        assert_eq!(seek.observe(&event("playback-restart")), SeekStep::Wait);
        assert_eq!(seek.observe(&reply(22, 2.0)), SeekStep::Finished(Some(Duration::from_secs(2))));

        let mut seek = PendingSeek::new(8, 23);
        seek.timed_out();
        assert_eq!(seek.timed_out(), SeekStep::Finished(None), "an unanswered read gives up");
    }
}
