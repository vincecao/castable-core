//! The cast session: one state value, one transition function.
//!
//! This is the planned design checked in `models/cast-session/CastReceiver.tla`.
//! The four rules from that model hold *by construction* here:
//!
//! - **What senders see matches the screen**: the transport state is computed
//!   from [`Phase`]; it is never stored separately.
//! - **A replaced cast never stays on screen**: there is only ever one
//!   [`Cast`]; a new cast replaces it and bumps the [`Gen`], and player events
//!   from an older generation are ignored.
//! - **Pressing Play is never lost**: Play during loading becomes
//!   [`AfterLoad::Play`] instead of error 701.
//! - **"Loading" only while something loads**: a failed or stopped load moves
//!   to [`Phase::Unloaded`], which reports Stopped.

use crate::descriptor::MediaDescriptor;
use crate::errors::CastError;
use crate::media_info::MediaInfo;
use crate::playback::{admit_media, PlaybackError, PlaybackStatus, SenderId, SenderOwner, TransportControl};
use crate::resume::{self, ResumePoint, StoppingPoint};
use crate::tracks::{self, MediaTrack, TrackKind};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Generation of a load. Each new load gets a new one, so late results from
/// an older load can be recognised and dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Gen(pub u64);

/// The player can seek within this region without a full media timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BufferedRange {
    #[serde(rename = "startSecs", with = "crate::time::secs")]
    pub start: Duration,
    #[serde(rename = "endSecs", with = "crate::time::secs")]
    pub end: Duration,
}

impl BufferedRange {
    pub fn contains(&self, position: Duration) -> bool {
        self.start <= position && position <= self.end
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BufferedSeek {
    id: u64,
    from: Duration,
    // Eviction or a gap abandons the target, but the player still owes a completion.
    target: Option<Duration>,
}

/// Position reports that may still be on their way when the player is sent elsewhere.
const LATE_REPORTS: u8 = 2;

/// Where this load starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Start {
    /// Nobody has said: an unfinished video continues where it stopped.
    Open,
    /// The position is already chosen: a seek, or a reopened player.
    Chosen,
    /// Continued from a stored point, until the next seek, Stop or the end.
    Resumed(Duration),
}

/// The media currently cast to the receiver.
#[derive(Debug, Clone, PartialEq)]
pub struct Cast {
    pub gen: Gen,
    pub media: MediaDescriptor,
    pub position: Duration,
    pub duration: Option<Duration>,
    start: Start,
    /// The player reached the end while it wasn't playing: a Pause crossed the end,
    /// or a seek went there. Its Play does nothing from there.
    at_end: bool,
    /// How many more reports from elsewhere count as late, after the player was sent to `position`.
    late_reports: u8,
    unseekable: bool,
    buffered_seek_ranges: Vec<BufferedRange>,
    buffered_seek_pending: Option<BufferedSeek>,
    buffered_seek_serial: u64,
    /// What the player reported about the media (resolution, codecs, ...).
    pub info: MediaInfo,
    format_hint: Option<&'static str>,
    download_bps: Option<u64>,
    /// Playback speed (1.0 is normal).
    pub rate: f64,
    /// The tracks the player found, with the selected ones marked.
    pub tracks: Vec<MediaTrack>,
}

impl Cast {
    /// A cache-only seek is not an absolute seek over the entire cast.
    pub fn can_seek(&self) -> bool {
        !self.unseekable && !self.media.is_live()
    }

    /// The player is being sent to `position`.
    fn go_to(&mut self, position: Duration) {
        self.position = position;
        self.at_end = false;
        self.late_reports = LATE_REPORTS;
    }

    /// Takes in where the player says it is, unless that is from before it was last sent
    /// elsewhere. A player that couldn't go there repeats itself, and is believed.
    fn moved_to(&mut self, position: Duration) {
        let sent_to = self.position;
        let arrived = position + Duration::from_secs(1) >= sent_to && position <= sent_to + Duration::from_secs(3);
        if self.late_reports > 0 && !arrived {
            self.late_reports -= 1;
        } else {
            self.late_reports = 0;
            self.position = position;
        }
    }

    /// Continues an unfinished video once its length, part of recognising it,
    /// is known. Whether it did: the player must then seek to `position`.
    fn resume(&mut self, points: &[ResumePoint]) -> bool {
        let (Start::Open, Some(length)) = (self.start, self.duration) else { return false };
        let Some(at) = resume::find(points, &self.media, length) else { return false };
        self.go_to(at);
        self.start = Start::Resumed(at);
        true
    }

    fn buffered_ranges(&self) -> &[BufferedRange] {
        if self.can_seek() {
            &[]
        } else {
            &self.buffered_seek_ranges
        }
    }
}

/// What to do once loading finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterLoad {
    Hold,
    Play,
}

/// Playback of loaded media.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Playback {
    Stopped,
    Playing,
    Paused,
}

/// Why media is not loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unloaded {
    StoppedWhileLoading,
    LoadFailed(CastError),
    /// The player went away (its process exited, its window was closed).
    PlayerClosed,
}

/// The whole session state. Each variant carries exactly the data that is
/// valid in it, so impossible combinations cannot be written down.
#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    /// Waiting for a cast.
    Idle,
    Loading {
        cast: Cast,
        then: AfterLoad,
        /// Choices to restore after reopening, independent of the new player's track reports.
        restore_tracks: Vec<(TrackKind, Option<String>)>,
    },
    Loaded {
        cast: Cast,
        playback: Playback,
    },
    /// A cast is set but nothing is loaded (stopped mid-load or load failed).
    Unloaded {
        cast: Cast,
        why: Unloaded,
    },
}

/// What the UI renders. Mirrors `ReceiverView` in `packages/protocol`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View<'a> {
    pub transport_state: &'static str,
    /// The cast this view shows. The screen sends it back with each press,
    /// so a press made on a replaced cast is dropped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gen: Option<Gen>,
    /// What to call the cast on screen: the sender's title, else the decoded
    /// file name (`MediaDescriptor::display_title`), so no UI decodes URLs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(flatten)]
    pub phase: PhaseView<'a>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "phase", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum PhaseView<'a> {
    Idle,
    Loading {
        media: &'a MediaDescriptor,
        play_when_ready: bool,
    },
    Loaded {
        media: &'a MediaDescriptor,
        playback: Playback,
        position_secs: f64,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_secs: Option<f64>,
        /// Playback continued from a stored point: offer to start over.
        #[serde(skip_serializing_if = "Option::is_none")]
        resumed_from_secs: Option<f64>,
        /// What to remember about this video now; absent this early in it.
        #[serde(skip_serializing_if = "Option::is_none")]
        stopping_point: Option<StoppingPoint>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        unseekable: bool,
        #[serde(skip_serializing_if = "<[_]>::is_empty")]
        buffered_seek_ranges: &'a [BufferedRange],
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        buffered_seek_pending: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        info: Option<&'a MediaInfo>,
        /// Container reported by the player, or inferred from the sender's media descriptor.
        #[serde(skip_serializing_if = "Option::is_none")]
        format: Option<&'a str>,
        /// Latest measured input throughput in bits per second.
        #[serde(skip_serializing_if = "Option::is_none")]
        download_bps: Option<u64>,
        /// A short quality badge from `info`: "1080p · HDR10".
        #[serde(skip_serializing_if = "Option::is_none")]
        quality_label: Option<String>,
        /// Playback speed (1 is normal).
        rate: f64,
        /// The tracks the player found; empty until it reports them.
        #[serde(skip_serializing_if = "<[_]>::is_empty")]
        tracks: &'a [MediaTrack],
    },
    Unloaded {
        media: &'a MediaDescriptor,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<&'a CastError>,
    },
}

/// The receiver transport state. Its wire labels are shared by DLNA and the receiver view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportState {
    NoMediaPresent,
    Stopped,
    Transitioning,
    Playing,
    PausedPlayback,
}

impl TransportState {
    pub fn as_str(self) -> &'static str {
        match self {
            TransportState::NoMediaPresent => "NO_MEDIA_PRESENT",
            TransportState::Stopped => "STOPPED",
            TransportState::Transitioning => "TRANSITIONING",
            TransportState::Playing => "PLAYING",
            TransportState::PausedPlayback => "PAUSED_PLAYBACK",
        }
    }
}

/// Transport commands from a sender or the receiver’s own screen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
#[allow(clippy::large_enum_variant)]
pub enum SenderCommand {
    SetUri(MediaDescriptor),
    Play,
    Pause,
    Stop,
    Seek {
        #[serde(rename = "toSecs", with = "crate::time::secs")]
        to: Duration,
    },
}

/// Events reported by the platform's player. Each names the load it is about.
/// JSON: `{"type":"loaded","gen":1,"durationSecs":90}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PlayerEvent {
    Loaded {
        gen: Gen,
        #[serde(
            rename = "durationSecs",
            default,
            with = "crate::time::opt_secs",
            skip_serializing_if = "Option::is_none"
        )]
        duration: Option<Duration>,
    },
    LoadFailed {
        gen: Gen,
        error: CastError,
    },
    Progress {
        gen: Gen,
        #[serde(rename = "positionSecs", with = "crate::time::secs")]
        position: Duration,
        #[serde(
            rename = "durationSecs",
            default,
            with = "crate::time::opt_secs",
            skip_serializing_if = "Option::is_none"
        )]
        duration: Option<Duration>,
    },
    /// Latest measured input throughput in bits per second, or unknown.
    DownloadSpeed {
        gen: Gen,
        #[serde(skip_serializing_if = "Option::is_none")]
        bps: Option<u64>,
    },
    /// Whether the player supports an absolute seek rather than only its cache.
    Seekability {
        gen: Gen,
        seekable: bool,
    },
    BufferedSeekRanges {
        gen: Gen,
        ranges: Vec<BufferedRange>,
    },
    BufferedSeekFinished {
        gen: Gen,
        id: u64,
        #[serde(
            rename = "positionSecs",
            default,
            with = "crate::time::opt_secs",
            skip_serializing_if = "Option::is_none"
        )]
        position: Option<Duration>,
    },
    Ended {
        gen: Gen,
    },
    /// What the player found out about the media; may come more than once.
    Info {
        gen: Gen,
        /// Boxed: much larger than the other events.
        info: Box<MediaInfo>,
    },
    /// The player went away: its process exited or its window was closed.
    /// Nothing is loaded any more, so a Play has to load the media again.
    Closed {
        gen: Gen,
    },
    /// The tracks in the media, with the selected ones marked; again whenever they change.
    Tracks {
        gen: Gen,
        tracks: Vec<MediaTrack>,
    },
}

impl PlayerEvent {
    /// Short name for logs.
    pub fn kind(&self) -> &'static str {
        match self {
            PlayerEvent::Loaded { .. } => "loaded",
            PlayerEvent::LoadFailed { .. } => "load_failed",
            PlayerEvent::Progress { .. } => "progress",
            PlayerEvent::DownloadSpeed { .. } => "download_speed",
            PlayerEvent::Seekability { .. } => "seekability",
            PlayerEvent::BufferedSeekRanges { .. } => "buffered_seek_ranges",
            PlayerEvent::BufferedSeekFinished { .. } => "buffered_seek_finished",
            PlayerEvent::Ended { .. } => "ended",
            PlayerEvent::Closed { .. } => "closed",
            PlayerEvent::Info { .. } => "info",
            PlayerEvent::Tracks { .. } => "tracks",
        }
    }

    pub fn gen(&self) -> Gen {
        match self {
            PlayerEvent::Loaded { gen, .. }
            | PlayerEvent::LoadFailed { gen, .. }
            | PlayerEvent::Progress { gen, .. }
            | PlayerEvent::DownloadSpeed { gen, .. }
            | PlayerEvent::Seekability { gen, .. }
            | PlayerEvent::BufferedSeekRanges { gen, .. }
            | PlayerEvent::BufferedSeekFinished { gen, .. }
            | PlayerEvent::Ended { gen }
            | PlayerEvent::Closed { gen }
            | PlayerEvent::Info { gen, .. }
            | PlayerEvent::Tracks { gen, .. } => *gen,
        }
    }
}

impl SenderCommand {
    /// Short name for logs.
    pub fn kind(&self) -> &'static str {
        match self {
            SenderCommand::SetUri(_) => "set_uri",
            SenderCommand::Play => "play",
            SenderCommand::Pause => "pause",
            SenderCommand::Stop => "stop",
            SenderCommand::Seek { .. } => "seek",
        }
    }
}

/// What a press on the receiver's own screen asks for: what a phone can ask
/// (play, pause, stop, seek), and what only the screen offers.
/// JSON: `{"type":"pause"}`, `{"type":"setRate","rate":1.5}`,
/// `{"type":"selectTrack","kind":"audio","id":"2"}`, `{"type":"setSleepTimer","minutes":30}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ScreenAction {
    Play,
    Pause,
    Stop,
    Seek {
        #[serde(rename = "toSecs", with = "crate::time::secs")]
        to: Duration,
    },
    SeekBuffered {
        #[serde(rename = "fromSecs", with = "crate::time::secs")]
        from: Duration,
        #[serde(rename = "toSecs", with = "crate::time::secs")]
        to: Duration,
    },
    /// Leave the video: back to the waiting screen (the back button).
    Close,
    /// 0..=100.
    SetVolume {
        volume: u8,
    },
    SetMuted {
        muted: bool,
    },
    /// Playback speed, one of [`crate::keys::SPEEDS`].
    SetRate {
        rate: f64,
    },
    /// `id: null`: subtitles off, or video back on automatic.
    SelectTrack {
        kind: TrackKind,
        #[serde(default)]
        id: Option<String>,
    },
    /// Stop after this many minutes; `null` cancels. The receiver keeps the
    /// clock (`castable-net`); the session never reads one.
    SetSleepTimer {
        #[serde(default)]
        minutes: Option<u32>,
    },
}

impl ScreenAction {
    /// The press as a phone's command, when a phone could have sent it.
    pub fn as_sender(&self) -> Option<SenderCommand> {
        Some(match self {
            ScreenAction::Play => SenderCommand::Play,
            ScreenAction::Pause => SenderCommand::Pause,
            ScreenAction::Stop => SenderCommand::Stop,
            ScreenAction::Seek { to } => SenderCommand::Seek { to: *to },
            _ => return None,
        })
    }

    /// Short name for logs.
    pub fn kind(&self) -> &'static str {
        match self {
            ScreenAction::Play => "play",
            ScreenAction::Pause => "pause",
            ScreenAction::Stop => "stop",
            ScreenAction::Seek { .. } => "seek",
            ScreenAction::SeekBuffered { .. } => "seek_buffered",
            ScreenAction::Close => "close",
            ScreenAction::SetVolume { .. } => "volume",
            ScreenAction::SetMuted { .. } => "mute",
            ScreenAction::SetRate { .. } => "rate",
            ScreenAction::SelectTrack { .. } => "track",
            ScreenAction::SetSleepTimer { .. } => "sleep_timer",
        }
    }
}

/// A press on the receiver's own screen, made while it showed cast `gen`.
/// JSON: `{"gen":1,"command":{"type":"pause"}}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScreenCommand {
    pub gen: Gen,
    pub command: ScreenAction,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// From a sender, carrying the ownership identity it speaks as.
    Sender {
        sender: SenderOwner,
        command: SenderCommand,
    },
    /// From the receiver's screen; dropped if its cast has been replaced.
    Screen(ScreenCommand),
    Player(PlayerEvent),
}

/// What the platform's player must do. A `Load` always replaces whatever
/// the player had, and `Stop` also cancels a load in flight.
/// JSON: `{"type":"load","gen":1,"media":{...}}`, `{"type":"seek","toSecs":30}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
#[allow(clippy::large_enum_variant)]
pub enum PlayerCommand {
    Load {
        gen: Gen,
        media: MediaDescriptor,
    },
    Play,
    Pause,
    Stop,
    /// Nothing stays loaded (the screen went back to waiting, or a `Stop` cancelled the load):
    /// release the media source, since a sender `Stop` alone rewinds and keeps it loaded. Always
    /// follows a `Stop`; players with nothing to release ignore it.
    Close,
    Seek {
        #[serde(rename = "toSecs", with = "crate::time::secs")]
        to: Duration,
    },
    SeekBuffered {
        id: u64,
        #[serde(rename = "fromSecs", with = "crate::time::secs")]
        from: Duration,
        #[serde(rename = "toSecs", with = "crate::time::secs")]
        to: Duration,
    },
    /// Volume 0..=100 (RenderingControl).
    SetVolume {
        volume: u8,
    },
    SetMuted {
        muted: bool,
    },
    /// Playback speed (1.0 is normal).
    SetRate {
        rate: f64,
    },
    /// Select the track `id` of `kind` (an id from the player's own `tracks`
    /// event); `None` turns subtitles off, or puts video back on automatic.
    SelectTrack {
        kind: TrackKind,
        #[serde(default)]
        id: Option<String>,
    },
}

/// The result of one input.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    pub commands: Vec<PlayerCommand>,
    /// The transport state or the current media changed; senders subscribed
    /// to events should be notified.
    pub changed: bool,
}

#[derive(Debug, Clone)]
pub struct Session {
    phase: Phase,
    last_gen: u64,
    owner: Option<SenderOwner>,
    route_retry_cancelled: bool,
    resume_points: Vec<ResumePoint>,
}

impl Default for Session {
    fn default() -> Self {
        Self { phase: Phase::Idle, last_gen: 0, owner: None, route_retry_cancelled: false, resume_points: Vec::new() }
    }
}

impl Session {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    pub fn cast(&self) -> Option<&Cast> {
        self.phase.cast()
    }

    /// Replaces the unfinished videos the screen remembers; empty while it
    /// keeps no history.
    pub fn set_resume_points(&mut self, points: Vec<ResumePoint>) {
        self.resume_points = points;
    }

    /// Who owns the current cast, or `None` when there is no owner: the cast
    /// is communal, or there is no cast.
    pub fn owner(&self) -> Option<&SenderOwner> {
        self.owner.as_ref()
    }

    pub fn transport_state(&self) -> TransportState {
        match &self.phase {
            Phase::Idle => TransportState::NoMediaPresent,
            Phase::Loading { .. } => TransportState::Transitioning,
            Phase::Loaded { playback: Playback::Playing, .. } => TransportState::Playing,
            Phase::Loaded { playback: Playback::Paused, .. } => TransportState::PausedPlayback,
            Phase::Loaded { playback: Playback::Stopped, .. } | Phase::Unloaded { .. } => TransportState::Stopped,
        }
    }

    /// A serializable snapshot for the UI (`ReceiverView` in `packages/protocol`).
    pub fn view(&self) -> View<'_> {
        let phase = match &self.phase {
            Phase::Idle => PhaseView::Idle,
            Phase::Loading { cast, then, .. } => {
                PhaseView::Loading { media: &cast.media, play_when_ready: *then == AfterLoad::Play }
            }
            Phase::Loaded { cast, playback } => PhaseView::Loaded {
                media: &cast.media,
                playback: *playback,
                position_secs: cast.position.as_secs_f64(),
                duration_secs: cast.duration.map(|d| d.as_secs_f64()),
                resumed_from_secs: match cast.start {
                    Start::Resumed(at) => Some(at.as_secs_f64()),
                    Start::Open | Start::Chosen => None,
                },
                // A stopped video is rewound, which says nothing about how far it got.
                stopping_point: cast
                    .duration
                    .filter(|_| *playback != Playback::Stopped)
                    .and_then(|duration| StoppingPoint::at(cast.position, duration)),
                unseekable: cast.unseekable,
                buffered_seek_ranges: cast.buffered_ranges(),
                buffered_seek_pending: cast.buffered_seek_pending.is_some(),
                info: Some(&cast.info).filter(|i| !i.is_empty()),
                format: cast.info.container.as_deref().or(cast.format_hint),
                download_bps: if *playback == Playback::Stopped { None } else { cast.download_bps },
                quality_label: cast.info.short_label(),
                rate: cast.rate,
                tracks: &cast.tracks,
            },
            Phase::Unloaded { cast, why } => PhaseView::Unloaded {
                media: &cast.media,
                error: match why {
                    Unloaded::LoadFailed(error) => Some(error),
                    Unloaded::StoppedWhileLoading | Unloaded::PlayerClosed => None,
                },
            },
        };
        let cast = self.cast();
        View {
            transport_state: self.transport_state().as_str(),
            gen: cast.map(|c| c.gen),
            title: cast.map(|c| c.media.display_title()),
            phase,
        }
    }

    pub fn playback_status(&self) -> PlaybackStatus {
        let cast = self.cast();
        PlaybackStatus {
            state: self.transport_state(),
            media: cast.map(|cast| cast.media.clone()),
            position: cast.map_or(Duration::ZERO, |cast| cast.position),
            duration: cast.and_then(|cast| cast.duration),
            rate: cast.map_or(1.0, |cast| cast.rate),
            controls: self.available_controls().collect(),
            error: self.playback_error().cloned(),
        }
    }

    pub(crate) fn playback_error(&self) -> Option<&CastError> {
        match &self.phase {
            Phase::Unloaded { why: Unloaded::LoadFailed(error), .. } => Some(error),
            _ => None,
        }
    }

    pub(crate) fn available_controls(&self) -> impl Iterator<Item = TransportControl> {
        use TransportControl as C;
        let controls: &[C] = match &self.phase {
            Phase::Idle => &[],
            Phase::Loading { .. } => &[C::Play, C::Pause, C::Stop, C::Seek],
            Phase::Loaded { playback: Playback::Playing, .. } => &[C::Pause, C::Stop, C::Seek],
            Phase::Loaded { .. } => &[C::Play, C::Stop, C::Seek],
            Phase::Unloaded { .. } => &[C::Play, C::Stop],
        };
        let can_seek = self.cast().is_some_and(Cast::can_seek);
        controls.iter().copied().filter(move |control| can_seek || *control != C::Seek)
    }

    /// Applies a transport command as `sender`, enforcing media admission and
    /// current-cast ownership. This is the narrow sender entry point over
    /// [`Session::handle`]. A valid load always takes over and names its sender
    /// as the new owner; every other transport command requires that sender to
    /// own the cast, unless the cast is ownerless and communal.
    pub fn sender_command(&mut self, sender: SenderOwner, command: SenderCommand) -> Result<Outcome, PlaybackError> {
        self.handle(Input::Sender { sender, command })
    }

    /// Whether another sender owns the current cast. An ownerless cast — the
    /// owner disconnected, or nobody loaded one yet — accepts every sender.
    pub(crate) fn owned_by_other_than(&self, sender: &SenderOwner) -> bool {
        self.owner.as_ref().is_some_and(|owner| owner != sender)
    }

    /// Releases the sender's ownership if it still owns the cast. Returns
    /// whether ownership was released: DLNA projections widen then, which
    /// is an event subscribers should hear about. A disconnected identity must
    /// not send later commands; a new connection gets a fresh identity.
    pub fn sender_disconnected(&mut self, id: &SenderId) -> bool {
        if matches!(&self.owner, Some(SenderOwner::Identified(owner)) if owner == id) {
            self.owner = None;
            true
        } else {
            false
        }
    }

    /// Reset provider-specific state after the routing adapter selects an eligible
    /// pre-start retry. The cast generation and pending Play intent are preserved.
    /// The adapter filters old attempt events and applies Stop before the new Load.
    pub fn retry_route(&mut self, permit: crate::routing::RouteRetry) -> Outcome {
        let gen = permit.cast();
        if self.route_retry_cancelled {
            return Outcome::default();
        }
        let (cast, then) = match &self.phase {
            Phase::Loading { cast, then, .. } if cast.gen == gen => (cast, *then),
            Phase::Loaded { cast, playback } if cast.gen == gen => {
                let then = if *playback == Playback::Playing { AfterLoad::Play } else { AfterLoad::Hold };
                (cast, then)
            }
            _ => return Outcome::default(),
        };
        let (mut phase, mut commands) = Phase::load_generation(cast.media.clone(), then, gen);
        if let Phase::Loading { cast: next, .. } = &mut phase {
            next.position = cast.position;
            next.start = cast.start;
            next.rate = cast.rate;
            next.unseekable = cast.unseekable;
        }
        let changed = !matches!(self.phase, Phase::Loading { .. });
        self.phase = phase;
        commands.insert(0, PlayerCommand::Stop);
        Outcome { commands, changed }
    }

    /// Applies reducer input. Sender input carries its ownership identity, so
    /// media admission and ownership are enforced here as well as through
    /// [`Session::sender_command`].
    pub fn handle(&mut self, mut input: Input) -> Result<Outcome, PlaybackError> {
        if let Input::Sender { sender, command } = &mut input {
            if let SenderCommand::SetUri(media) = command {
                admit_media(media)?;
            } else if self.owned_by_other_than(sender) {
                return Err(PlaybackError::NotOwner);
            }
        }

        let before = (self.transport_state(), self.cast().map(|c| (c.gen, c.can_seek())));
        let current_gen = self.cast().map(|cast| cast.gen);
        let takes_over = match &input {
            Input::Sender { sender, command: SenderCommand::SetUri(_) } => Some(sender.clone()),
            _ => None,
        };
        let stop = match &input {
            Input::Sender { command: SenderCommand::Stop, .. } => true,
            Input::Screen(ScreenCommand { gen, command: ScreenAction::Stop }) => current_gen == Some(*gen),
            _ => false,
        };
        let phase = std::mem::replace(&mut self.phase, Phase::Idle);
        let (phase, result) = match input {
            Input::Sender { command, .. } => phase.on_sender(command, &mut self.last_gen),
            // A press made on a cast that has since been replaced is dropped:
            // it was meant for a video that is no longer there.
            Input::Screen(press) if phase.cast().map(|c| c.gen) != Some(press.gen) => (phase, Ok(vec![])),
            Input::Screen(press) => phase.on_screen(press.command, &mut self.last_gen),
            Input::Player(ev) => {
                let (phase, commands) = phase.on_player(ev, &self.resume_points);
                (phase, Ok(commands))
            }
        };
        // A refusal hands the phase back unchanged, so there is nothing to restore.
        self.phase = phase;
        let commands = result?;
        if takes_over.is_some() || self.cast().is_none() {
            self.owner = None;
        }
        if let Some(sender) = takes_over {
            self.owner = Some(sender);
        }
        if self.cast().map(|cast| cast.gen) != current_gen {
            self.route_retry_cancelled = false;
        } else if stop {
            self.route_retry_cancelled = true;
        }
        let after = (self.transport_state(), self.cast().map(|c| (c.gen, c.can_seek())));
        Ok(Outcome { commands, changed: before != after })
    }
}

/// A length of 0 means the player doesn't know it yet, not "ends at 0".
fn known(duration: Option<Duration>) -> Option<Duration> {
    duration.filter(|duration| !duration.is_zero())
}

/// The transitions: pure functions from a phase and an input to the next
/// phase and what the player must do.
impl Phase {
    /// Starts loading `media` as a new generation.
    fn load(media: MediaDescriptor, then: AfterLoad, last_gen: &mut u64) -> (Phase, Vec<PlayerCommand>) {
        *last_gen += 1;
        Self::load_generation(media, then, Gen(*last_gen))
    }

    fn load_generation(media: MediaDescriptor, then: AfterLoad, gen: Gen) -> (Phase, Vec<PlayerCommand>) {
        let cast = Cast {
            gen,
            media: media.clone(),
            position: Duration::ZERO,
            duration: None,
            start: Start::Open,
            at_end: false,
            late_reports: 0,
            unseekable: false,
            buffered_seek_ranges: Vec::new(),
            buffered_seek_pending: None,
            buffered_seek_serial: 0,
            info: MediaInfo::default(),
            format_hint: media.format(),
            download_bps: None,
            rate: 1.0,
            tracks: Vec::new(),
        };
        (Phase::Loading { cast, then, restore_tracks: Vec::new() }, vec![PlayerCommand::Load { gen, media }])
    }

    fn on_sender(self, cmd: SenderCommand, last_gen: &mut u64) -> (Phase, Result<Vec<PlayerCommand>, PlaybackError>) {
        use PlayerCommand as P;
        use SenderCommand as S;
        let ok = |(phase, commands): (Phase, Vec<PlayerCommand>)| (phase, Ok(commands));
        let refuse = |phase: Phase| (phase, Err(PlaybackError::TransitionNotAvailable));
        match (self, cmd) {
            // A new cast always replaces the old one, whatever the state.
            (_, S::SetUri(media)) => ok(Phase::load(media, AfterLoad::Hold, last_gen)),
            (Phase::Idle, _) => refuse(Phase::Idle),

            // Play: during loading it is remembered; after a failure it retries.
            (Phase::Loading { cast, restore_tracks, .. }, S::Play) => {
                ok((Phase::Loading { cast, then: AfterLoad::Play, restore_tracks }, vec![]))
            }
            // Paused at the very end: play it again, as after an ordinary end.
            (Phase::Loaded { mut cast, .. }, S::Play) if cast.at_end => {
                cast.go_to(Duration::ZERO);
                cast.start = Start::Chosen;
                let commands = vec![P::Seek { to: Duration::ZERO }, P::Play];
                ok((Phase::Loaded { cast, playback: Playback::Playing }, commands))
            }
            (Phase::Loaded { cast, playback }, S::Play) => {
                let commands = if playback == Playback::Playing { vec![] } else { vec![P::Play] };
                ok((Phase::Loaded { cast, playback: Playback::Playing }, commands))
            }
            // After the player was closed (you closed its window), it opens again where it was:
            // the load seeks there once loaded, as for a seek sent while loading,
            // and restores the speed and track selection too.
            (Phase::Unloaded { cast, why }, S::Play) => {
                let resume = if why == Unloaded::PlayerClosed && !cast.media.is_live() {
                    let at = if cast.can_seek() { cast.position } else { Duration::ZERO };
                    // Closed before anything chose a position: that is still open.
                    let undecided = cast.start == Start::Open && cast.position.is_zero();
                    let start = if undecided { Start::Open } else { Start::Chosen };
                    Some((at, start, cast.rate, cast.tracks))
                } else {
                    None
                };
                let (mut phase, commands) = Phase::load(cast.media, AfterLoad::Play, last_gen);
                if let (Phase::Loading { cast, restore_tracks, .. }, Some((at, start, rate, tracks))) =
                    (&mut phase, resume)
                {
                    cast.position = at;
                    cast.start = start;
                    cast.rate = rate;
                    for kind in [TrackKind::Audio, TrackKind::Video, TrackKind::Subtitle] {
                        let mut of_kind = tracks.iter().filter(|track| track.kind == kind).peekable();
                        if of_kind.peek().is_some() {
                            let id = of_kind.find(|track| track.selected).map(|track| track.id.clone());
                            restore_tracks.push((kind, id));
                        }
                    }
                    cast.tracks = tracks;
                }
                ok((phase, commands))
            }

            // Pause
            (Phase::Loading { cast, restore_tracks, .. }, S::Pause) => {
                ok((Phase::Loading { cast, then: AfterLoad::Hold, restore_tracks }, vec![]))
            }
            (Phase::Loaded { cast, playback: Playback::Playing }, S::Pause) => {
                ok((Phase::Loaded { cast, playback: Playback::Paused }, vec![P::Pause]))
            }
            (phase @ Phase::Loaded { playback: Playback::Paused, .. }, S::Pause) => ok((phase, vec![])),
            (phase @ (Phase::Loaded { .. } | Phase::Unloaded { .. }), S::Pause) => refuse(phase),

            // Stop: cancels a load; rewinds loaded media. A cancelled load keeps no
            // position: a later Play reloads from the start, and so says the status.
            (Phase::Loading { mut cast, .. }, S::Stop) => {
                cast.position = Duration::ZERO;
                // Close too: the player may have finished loading just before this Stop, and
                // would then keep the media, and its download, for a cast that has none loaded.
                ok((Phase::Unloaded { cast, why: Unloaded::StoppedWhileLoading }, vec![P::Stop, P::Close]))
            }
            (Phase::Loaded { mut cast, playback }, S::Stop) => {
                // Sought to its end while stopped, it still has to go back.
                let rewound = playback == Playback::Stopped && !cast.at_end;
                cast.go_to(Duration::ZERO);
                cast.start = Start::Chosen;
                cast.buffered_seek_pending = None;
                cast.download_bps = None;
                let commands = if rewound { vec![] } else { vec![P::Stop] };
                ok((Phase::Loaded { cast, playback: Playback::Stopped }, commands))
            }
            (phase @ Phase::Unloaded { .. }, S::Stop) => ok((phase, vec![])),

            // Seek: live media can't seek. Many senders seek right after casting,
            // while it still loads: remember where to start, like a Play.
            (phase @ (Phase::Loading { .. } | Phase::Loaded { .. }), S::Seek { .. })
                if phase.cast().is_some_and(|c| !c.can_seek()) =>
            {
                (phase, Err(PlaybackError::SeekUnavailable))
            }
            (phase @ Phase::Loaded { .. }, S::Seek { to })
                if phase.cast().and_then(|c| c.duration).is_some_and(|d| to > d) =>
            {
                (phase, Err(PlaybackError::SeekOutOfRange))
            }
            (Phase::Loaded { mut cast, playback }, S::Seek { to }) => {
                cast.go_to(to);
                cast.start = Start::Chosen;
                ok((Phase::Loaded { cast, playback }, vec![P::Seek { to }]))
            }
            (Phase::Loading { mut cast, then, restore_tracks }, S::Seek { to }) => {
                cast.position = to;
                cast.start = Start::Chosen;
                ok((Phase::Loading { cast, then, restore_tracks }, vec![]))
            }
            (phase @ Phase::Unloaded { .. }, S::Seek { .. }) => refuse(phase),
        }
    }

    /// A screen press. Transport presses act as a phone's would; the rest
    /// are the screen's own. Volume and the sleep timer aren't the cast's:
    /// the renderer and the receiver handle them before they get here.
    fn on_screen(self, action: ScreenAction, last_gen: &mut u64) -> (Phase, Result<Vec<PlayerCommand>, PlaybackError>) {
        use ScreenAction as A;
        if let Some(cmd) = action.as_sender() {
            return self.on_sender(cmd, last_gen);
        }
        match (self, action) {
            (phase, A::Play | A::Pause | A::Stop | A::Seek { .. }) => {
                unreachable!("handled as a phone's command: {phase:?}")
            }
            (
                Phase::Loaded { mut cast, playback: playback @ (Playback::Playing | Playback::Paused) },
                A::SeekBuffered { from, to },
            ) => {
                let commands = if cast.buffered_seek_pending.is_none()
                    && cast.position == from
                    && from != to
                    && cast.buffered_ranges().iter().any(|range| range.contains(from) && range.contains(to))
                {
                    cast.at_end = false;
                    cast.start = Start::Chosen;
                    cast.buffered_seek_serial += 1;
                    let id = cast.buffered_seek_serial;
                    cast.buffered_seek_pending = Some(BufferedSeek { id, from, target: Some(to) });
                    vec![PlayerCommand::SeekBuffered { id, from, to }]
                } else {
                    vec![]
                };
                (Phase::Loaded { cast, playback }, Ok(commands))
            }
            (phase, A::SeekBuffered { .. }) => (phase, Ok(vec![])),
            // Back to waiting: whatever was loaded or loading is stopped.
            (Phase::Idle, A::Close) => (Phase::Idle, Ok(vec![])),
            (Phase::Unloaded { .. }, A::Close) => (Phase::Idle, Ok(vec![])),
            (Phase::Loading { .. } | Phase::Loaded { .. }, A::Close) => {
                (Phase::Idle, Ok(vec![PlayerCommand::Stop, PlayerCommand::Close]))
            }
            (Phase::Loaded { mut cast, playback }, A::SetRate { rate }) if crate::keys::SPEEDS.contains(&rate) => {
                cast.rate = rate;
                (Phase::Loaded { cast, playback }, Ok(vec![PlayerCommand::SetRate { rate }]))
            }
            (phase, A::SetRate { .. }) => (phase, Err(PlaybackError::InvalidArgs)),
            (Phase::Loaded { mut cast, playback }, A::SelectTrack { kind, id }) => {
                tracks::select(&mut cast.tracks, kind, id.as_deref());
                (Phase::Loaded { cast, playback }, Ok(vec![PlayerCommand::SelectTrack { kind, id }]))
            }
            (phase, A::SelectTrack { .. }) => (phase, Err(PlaybackError::TransitionNotAvailable)),
            // Not the cast's (see above): nothing for the session to do.
            (phase, A::SetVolume { .. } | A::SetMuted { .. } | A::SetSleepTimer { .. }) => (phase, Ok(vec![])),
        }
    }

    fn on_player(self, ev: PlayerEvent, resume_points: &[ResumePoint]) -> (Phase, Vec<PlayerCommand>) {
        // Events from an older load are dropped here, in one place.
        if self.cast().map(|c| c.gen) != Some(ev.gen()) {
            return (self, vec![]);
        }
        match (self, ev) {
            (Phase::Loading { mut cast, then, restore_tracks }, PlayerEvent::Loaded { duration, .. }) => {
                cast.duration = known(duration).filter(|_| cast.can_seek());
                if !cast.can_seek() || cast.duration.is_some_and(|d| cast.position > d) {
                    cast.position = Duration::ZERO; // a seek past the end: start at the start
                }
                cast.resume(resume_points);
                let mut commands = Vec::new();
                if cast.position > Duration::ZERO {
                    cast.go_to(cast.position);
                    commands.push(PlayerCommand::Seek { to: cast.position });
                }
                // Restore the saved choices after loading. The player may have
                // reported its default track selection in the meantime.
                if cast.rate != 1.0 {
                    commands.push(PlayerCommand::SetRate { rate: cast.rate });
                }
                for (kind, id) in restore_tracks {
                    tracks::select(&mut cast.tracks, kind, id.as_deref());
                    commands.push(PlayerCommand::SelectTrack { kind, id });
                }
                let playback = match then {
                    AfterLoad::Play => {
                        commands.push(PlayerCommand::Play);
                        Playback::Playing
                    }
                    AfterLoad::Hold => Playback::Stopped,
                };
                (Phase::Loaded { cast, playback }, commands)
            }
            // A failed load resumes nowhere: a later Play reloads from the start,
            // so the kept position is rewound rather than reported as playback progress.
            (Phase::Loading { mut cast, .. }, PlayerEvent::LoadFailed { error, .. }) => {
                cast.position = Duration::ZERO;
                (Phase::Unloaded { cast, why: Unloaded::LoadFailed(error) }, vec![])
            }
            // Media that fails mid-playback: make sure the player is stopped too.
            (Phase::Loaded { mut cast, .. }, PlayerEvent::LoadFailed { error, .. }) => {
                cast.position = Duration::ZERO;
                (Phase::Unloaded { cast, why: Unloaded::LoadFailed(error) }, vec![PlayerCommand::Stop])
            }
            (Phase::Loaded { mut cast, playback }, PlayerEvent::Progress { position, duration, .. }) => {
                let length_was_unknown = cast.duration.is_none();
                cast.moved_to(position);
                if cast.can_seek() {
                    cast.duration = known(duration).or(cast.duration);
                }
                // Some players learn the length only after loading. Further in,
                // a jump would interrupt someone already watching.
                let commands = if length_was_unknown && position < resume::MIN_WATCHED && cast.resume(resume_points) {
                    vec![PlayerCommand::Seek { to: cast.position }]
                } else {
                    vec![]
                };
                (Phase::Loaded { cast, playback }, commands)
            }
            (mut phase @ (Phase::Loading { .. } | Phase::Loaded { .. }), PlayerEvent::DownloadSpeed { bps, .. }) => {
                let cast = match &mut phase {
                    Phase::Loading { cast, .. } | Phase::Loaded { cast, .. } => cast,
                    _ => unreachable!(),
                };
                cast.download_bps = bps;
                (phase, vec![])
            }
            (mut phase @ (Phase::Loading { .. } | Phase::Loaded { .. }), PlayerEvent::Seekability { seekable, .. }) => {
                let cast = match &mut phase {
                    Phase::Loading { cast, .. } | Phase::Loaded { cast, .. } => cast,
                    _ => unreachable!(),
                };
                cast.unseekable = !seekable;
                if cast.can_seek() {
                    cast.buffered_seek_ranges.clear();
                    cast.buffered_seek_pending = None;
                } else {
                    // A seek sent before may never land: believe the next report.
                    cast.late_reports = 0;
                    cast.duration = None;
                    // Players can report this after loading: a seek to the
                    // stored point can't be relied on, so don't claim it.
                    if let Start::Resumed(at) = cast.start {
                        cast.start = Start::Chosen;
                        if cast.position == at {
                            cast.position = Duration::ZERO;
                        }
                    }
                }
                (phase, vec![])
            }
            (Phase::Loaded { mut cast, playback }, PlayerEvent::BufferedSeekRanges { ranges, .. }) => {
                if !cast.can_seek() {
                    if let Some(seek) = &mut cast.buffered_seek_pending {
                        seek.target = seek.target.filter(|target| {
                            ranges.iter().any(|range| range.contains(seek.from) && range.contains(*target))
                        });
                    }
                    cast.buffered_seek_ranges = ranges;
                }
                (Phase::Loaded { cast, playback }, vec![])
            }
            (Phase::Loaded { mut cast, playback }, PlayerEvent::BufferedSeekFinished { id, position, .. }) => {
                // A completion from before a Stop belongs to a seek already abandoned.
                if let Some(seek) = cast.buffered_seek_pending.filter(|seek| seek.id == id) {
                    cast.buffered_seek_pending = None;
                    if let Some((target, position)) = seek.target.zip(position) {
                        if cast.buffered_ranges().iter().any(|range| {
                            range.contains(seek.from) && range.contains(target) && range.contains(position)
                        }) {
                            cast.position = position;
                            cast.late_reports = 0;
                        }
                    }
                }
                (Phase::Loaded { cast, playback }, vec![])
            }
            // Stop too: a Play sent just before the end can reach the player
            // after it, and a browser restarts an ended video on play().
            (Phase::Loaded { mut cast, playback: Playback::Playing }, PlayerEvent::Ended { .. }) => {
                cast.go_to(Duration::ZERO);
                cast.start = Start::Chosen;
                cast.buffered_seek_pending = None;
                cast.download_bps = None;
                (Phase::Loaded { cast, playback: Playback::Stopped }, vec![PlayerCommand::Stop])
            }
            (Phase::Loaded { mut cast, playback }, PlayerEvent::Ended { .. }) => {
                cast.at_end = true;
                (Phase::Loaded { cast, playback }, vec![])
            }
            // Facts about the media: kept with the cast, no state change.
            (Phase::Loading { mut cast, then, restore_tracks }, PlayerEvent::Info { info, .. }) => {
                cast.info.merge(&info);
                (Phase::Loading { cast, then, restore_tracks }, vec![])
            }
            (Phase::Loaded { mut cast, playback }, PlayerEvent::Info { info, .. }) => {
                cast.info.merge(&info);
                (Phase::Loaded { cast, playback }, vec![])
            }
            (Phase::Loading { mut cast, then, restore_tracks }, PlayerEvent::Tracks { tracks, .. }) => {
                cast.tracks = tracks;
                (Phase::Loading { cast, then, restore_tracks }, vec![])
            }
            (Phase::Loaded { mut cast, playback }, PlayerEvent::Tracks { tracks, .. }) => {
                cast.tracks = tracks;
                (Phase::Loaded { cast, playback }, vec![])
            }
            // The player is gone: nothing is loaded, so Play loads it again.
            (Phase::Loading { cast, .. } | Phase::Loaded { cast, .. }, PlayerEvent::Closed { .. }) => {
                (Phase::Unloaded { cast, why: Unloaded::PlayerClosed }, vec![])
            }
            // Anything else (a duplicate event, a late progress tick) changes nothing.
            (phase, _) => (phase, vec![]),
        }
    }

    pub fn cast(&self) -> Option<&Cast> {
        match self {
            Phase::Idle => None,
            Phase::Loading { cast, .. } | Phase::Loaded { cast, .. } | Phase::Unloaded { cast, .. } => Some(cast),
        }
    }
}
