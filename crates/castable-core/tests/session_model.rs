//! Checks the session against the rules of the TLA+ model
//! (`models/cast-session/CastReceiver.tla`):
//!
//! 1. the four bug paths the model found in a naive receiver, replayed step by step;
//! 2. an exhaustive search over every sequence of inputs up to a depth, with a
//!    fake player that also delivers late events from older loads.
//!
//! Sender inputs go through `Session::sender_command`, the same enforcing entry
//! point the network adapters use. The search uses three sender identities —
//! anonymous plus two connections — and checks ownership and media admission
//! together with the transport rules.

use castable_core::*;
use std::collections::HashMap;
use std::time::Duration;

/// A player that does what it is told. It cancels a load on `Load`/`Stop`,
/// but events from older loads may still arrive late (that is a channel race
/// the session must survive).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
struct FakePlayer {
    loading: Option<Gen>,
    shown: Option<Gen>,
    playing: bool,
    /// It stands at the end, where pressing Play does nothing until it is sent elsewhere.
    at_end: bool,
    issued: Vec<Gen>,
}

impl FakePlayer {
    fn apply(&mut self, cmd: &PlayerCommand) {
        if !matches!(cmd, PlayerCommand::Play | PlayerCommand::Pause) {
            self.at_end = false;
        }
        match cmd {
            PlayerCommand::Load { gen, .. } => {
                self.loading = Some(*gen);
                self.shown = None;
                self.playing = false;
                self.issued.push(*gen);
            }
            PlayerCommand::Play => {
                assert!(self.shown.is_some(), "Play sent with nothing loaded");
                self.playing = !self.at_end;
            }
            PlayerCommand::Pause => self.playing = false,
            PlayerCommand::Close => {
                self.loading = None;
                self.shown = None;
                self.playing = false;
            }
            PlayerCommand::Stop => {
                self.playing = false;
                self.loading = None;
            }
            PlayerCommand::Seek { .. } | PlayerCommand::SeekBuffered { .. } => {
                assert!(self.shown.is_some(), "Seek sent with nothing loaded")
            }
            // Not part of the transport model.
            PlayerCommand::SetVolume { .. }
            | PlayerCommand::SetMuted { .. }
            | PlayerCommand::SetRate { .. }
            | PlayerCommand::SelectTrack { .. } => {}
        }
    }

    /// The player's own state change when it emits `ev` (none for a late event).
    fn emit(&mut self, ev: &PlayerEvent) {
        match ev {
            PlayerEvent::Loaded { gen, .. } if self.loading == Some(*gen) => {
                self.loading = None;
                self.shown = Some(*gen);
            }
            PlayerEvent::LoadFailed { gen, .. } if self.loading == Some(*gen) => self.loading = None,
            PlayerEvent::LoadFailed { gen, .. } if self.shown == Some(*gen) => {
                self.shown = None;
                self.playing = false;
            }
            // Also while paused: a seek to the end, or a Pause that crossed it.
            PlayerEvent::Ended { gen } if self.shown == Some(*gen) => {
                self.playing = false;
                self.at_end = true;
            }
            PlayerEvent::Closed { gen } if self.shown == Some(*gen) || self.loading == Some(*gen) => {
                *self = FakePlayer { issued: std::mem::take(&mut self.issued), ..FakePlayer::default() };
            }
            _ => {} // late or duplicate event: the player itself does nothing
        }
    }
}

/// The small finite sender set the exhaustive search needs. `Anonymous` is the
/// shared DLNA/replay owner; the other two are independent connection identities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SenderKey {
    Anonymous,
    First,
    Second,
}

impl SenderKey {
    const ALL: [Self; 3] = [Self::Anonymous, Self::First, Self::Second];
    const IDENTIFIED: [Self; 2] = [Self::First, Self::Second];
}

#[derive(Debug, Clone)]
struct Senders {
    first: SenderId,
    second: SenderId,
}

impl Senders {
    fn new() -> Self {
        Self { first: SenderId::default(), second: SenderId::default() }
    }

    fn owner(&self, key: SenderKey) -> SenderOwner {
        match key {
            SenderKey::Anonymous => SenderOwner::Anonymous,
            SenderKey::First => SenderOwner::Identified(self.first.clone()),
            SenderKey::Second => SenderOwner::Identified(self.second.clone()),
        }
    }

    fn id(&self, key: SenderKey) -> Option<&SenderId> {
        match key {
            SenderKey::Anonymous => None,
            SenderKey::First => Some(&self.first),
            SenderKey::Second => Some(&self.second),
        }
    }
}

/// Harness inputs mirror the session's `Input`, with senders given as keys the
/// harness maps to stable `SenderOwner` values, plus sender disconnects.
#[derive(Debug, Clone)]
enum TestInput {
    Sender { sender: SenderKey, command: SenderCommand },
    Disconnect(SenderKey),
    Screen(ScreenCommand),
    Player(PlayerEvent),
}

/// The harness state: the session, the player, whether the sender's last
/// intent was "play" (the model's `asked`), and the ownership the transition
/// contract requires. `expected_owner = None` is the ownerless communal state.
#[derive(Debug, Clone)]
struct World {
    session: Session,
    player: FakePlayer,
    senders: Senders,
    expected_owner: Option<SenderKey>,
    asked: bool,
    casts: usize,
}

impl World {
    fn new() -> Self {
        Self {
            session: Session::new(),
            player: FakePlayer::default(),
            senders: Senders::new(),
            expected_owner: None,
            asked: false,
            casts: 0,
        }
    }

    fn send(&mut self, input: TestInput) -> Result<Outcome, PlaybackError> {
        if let TestInput::Player(ev) = &input {
            self.player.emit(ev);
        }
        if let TestInput::Disconnect(sender) = input {
            return self.disconnect(sender).map(|_| Outcome::default());
        }

        let before = self.session.phase().clone();
        let before_owner = self.session.owner().cloned();
        // A screen press counts as the user's intent only if it was made on the
        // cast that was current when it arrived. Compute that before the
        // transition: a resume can start a new generation.
        let screen_intent = match &input {
            TestInput::Screen(press) if Some(press.gen) == self.current_gen() => press.command.as_sender(),
            TestInput::Screen(_) => None,
            _ => None,
        };
        let not_owner = match &input {
            TestInput::Sender { sender, command } => {
                !matches!(command, SenderCommand::SetUri(_))
                    && self.expected_owner.is_some_and(|owner| owner != *sender)
            }
            _ => false,
        };
        let is_load = matches!(&input, TestInput::Sender { command: SenderCommand::SetUri(_), .. });
        let invalid_load = match &input {
            TestInput::Sender { command: SenderCommand::SetUri(media), .. } => web_url(&media.url).is_none(),
            _ => false,
        };

        let result = match input.clone() {
            TestInput::Sender { sender, command } => self.session.sender_command(self.senders.owner(sender), command),
            TestInput::Screen(press) => self.session.handle(Input::Screen(press)),
            TestInput::Player(event) => self.session.handle(Input::Player(event)),
            TestInput::Disconnect(_) => unreachable!("disconnects return before the reducer"),
        };
        let out = match result {
            Ok(out) => {
                assert!(!not_owner, "a non-owner command was accepted");
                assert!(!invalid_load, "an invalid load was admitted");
                for c in &out.commands {
                    self.player.apply(c);
                }
                out
            }
            Err(e) => {
                assert_eq!(self.session.phase(), &before, "an error must leave the session unchanged");
                assert_eq!(self.session.owner(), before_owner.as_ref(), "an error must leave ownership unchanged");
                if not_owner {
                    assert_eq!(
                        e,
                        PlaybackError::NotOwner,
                        "a non-owner command must fail before transition validation"
                    );
                } else {
                    assert_ne!(e, PlaybackError::NotOwner, "an owner or communal command was refused as a non-owner");
                    if invalid_load {
                        assert_eq!(e, PlaybackError::InvalidArgs, "an invalid load must fail admission");
                    } else if is_load {
                        panic!("a valid load must be admitted and take over: {e}");
                    }
                }
                return Err(e);
            }
        };

        if let TestInput::Sender { sender, command: SenderCommand::SetUri(_) } = &input {
            self.expected_owner = Some(*sender);
        }
        if self.session.cast().is_none() {
            self.expected_owner = None;
        }
        self.track_intent(&input, screen_intent);
        Ok(out)
    }

    fn disconnect(&mut self, sender: SenderKey) -> Result<(), PlaybackError> {
        let id = self.senders.id(sender).expect("only identified senders disconnect");
        let released = self.session.sender_disconnected(id);
        let expected = self.expected_owner == Some(sender);
        assert_eq!(released, expected, "disconnect must release exactly the current owner's claim");
        if released {
            self.expected_owner = None;
        }
        Ok(())
    }

    fn track_intent(&mut self, input: &TestInput, screen_intent: Option<SenderCommand>) {
        if let Some(command) = screen_intent {
            self.track_command(&command);
            return;
        }
        match input {
            TestInput::Sender { command, .. } => self.track_command(command),
            // The current video ended or failed: the old Play request is used up,
            // unless the session is still honouring it. A late event from a
            // replaced cast is ignored by the session and must not erase that intent.
            TestInput::Player(event)
                if matches!(
                    event,
                    PlayerEvent::Ended { .. } | PlayerEvent::LoadFailed { .. } | PlayerEvent::Closed { .. }
                ) && Some(event.gen()) == self.current_gen()
                    && !matches!(self.session.phase(), Phase::Loading { then: AfterLoad::Play, .. })
                    && self.session.transport_state() != TransportState::Playing =>
            {
                self.asked = false
            }
            _ => {}
        }
    }

    fn track_command(&mut self, command: &SenderCommand) {
        match command {
            SenderCommand::SetUri(_) => {
                self.asked = false;
                self.casts += 1;
            }
            SenderCommand::Play => self.asked = true,
            SenderCommand::Pause | SenderCommand::Stop => self.asked = false,
            SenderCommand::Seek { .. } => {}
        }
    }

    fn current_gen(&self) -> Option<Gen> {
        self.session.cast().map(|c| c.gen)
    }

    fn expected_session_owner(&self) -> Option<SenderOwner> {
        self.expected_owner.map(|sender| self.senders.owner(sender))
    }

    /// The rules of the model. Returns the name of the first broken rule.
    fn broken_rule(&self) -> Option<&'static str> {
        let state = self.session.transport_state();
        let p = &self.player;
        if p.playing != (state == TransportState::Playing) {
            return Some("ScreenMatchesState");
        }
        if p.shown.is_some() && p.shown != self.current_gen() {
            return Some("NeverShowsOldCast");
        }
        if self.asked && p.shown.is_some() && p.shown == self.current_gen() && p.loading.is_none() && !p.playing {
            return Some("PlayIsNeverLost");
        }
        if state == TransportState::Transitioning && p.loading != self.current_gen() {
            return Some("NeverStuckLoading");
        }
        let expected_owner = self.expected_session_owner();
        if self.session.owner() != expected_owner.as_ref() {
            return Some("OwnershipMatchesModel");
        }
        if self.session.cast().is_some_and(|cast| !media_was_admitted(&cast.media)) {
            return Some("OnlyAdmittedMedia");
        }
        None
    }

    fn inputs(&self) -> Vec<TestInput> {
        let mut v = Vec::new();
        for sender in SenderKey::ALL {
            for command in [
                SenderCommand::Play,
                SenderCommand::Pause,
                SenderCommand::Stop,
                SenderCommand::Seek { to: Duration::from_secs(5) },
            ] {
                v.push(TestInput::Sender { sender, command });
            }
            if self.casts < 2 {
                v.push(TestInput::Sender { sender, command: SenderCommand::SetUri(media_for_cast(self.casts)) });
            }
        }
        // Admission is independent of playback state, so one invalid load in
        // every state is enough; it must always be a refusal, never a successor.
        v.push(TestInput::Sender {
            sender: SenderKey::First,
            command: SenderCommand::SetUri(MediaDescriptor::video("http://127.0.0.1/private.mp4")),
        });
        for sender in SenderKey::IDENTIFIED {
            v.push(TestInput::Disconnect(sender));
        }
        for &gen in &self.player.issued {
            v.push(TestInput::Player(PlayerEvent::Loaded { gen, duration: Some(Duration::from_secs(60)) }));
            v.push(TestInput::Player(PlayerEvent::Seekability { gen, seekable: false }));
            v.push(TestInput::Player(PlayerEvent::Seekability { gen, seekable: true }));
            v.push(TestInput::Player(PlayerEvent::LoadFailed {
                gen,
                error: CastError::with_detail(ErrorCode::NotFound, "404"),
            }));
            v.push(TestInput::Player(PlayerEvent::Ended { gen }));
            v.push(TestInput::Player(PlayerEvent::Closed { gen }));
            // Presses on the receiver's screen, made while it showed `gen`
            // (stale ones are made on a cast that has since been replaced).
            v.push(TestInput::Screen(ScreenCommand { gen, command: ScreenAction::Play }));
            v.push(TestInput::Screen(ScreenCommand { gen, command: ScreenAction::Pause }));
            v.push(TestInput::Screen(ScreenCommand { gen, command: ScreenAction::Close }));
        }
        v
    }

    fn key(&self) -> String {
        format!("{:?}|{:?}|{:?}|{}|{}", self.session.phase(), self.player, self.expected_owner, self.asked, self.casts)
    }
}

/// The admission invariant: the player may only see canonical web media, with
/// no sender header but an admitted one and nested URLs canonicalized or dropped.
fn media_was_admitted(media: &MediaDescriptor) -> bool {
    web_url(&media.url) == Some(media.url.as_str())
        && media.headers.iter().all(|(name, value)| admitted_header(name, value) == Some(name.as_str()))
        && media.subtitles.iter().all(|subtitle| web_url(&subtitle.url) == Some(subtitle.url.as_str()))
        && media.artwork_url.as_ref().is_none_or(|url| web_url(url) == Some(url.as_str()))
}

/// The second valid cast exercises admission instead of only acceptance: its
/// spelling is padded, it carries an admitted and a refused header, and its artwork and one
/// subtitle need the same canonicalization as the main URL. A loopback subtitle
/// must be dropped.
fn media_for_cast(index: usize) -> MediaDescriptor {
    if index == 0 {
        return MediaDescriptor::video("https://media.example.com/1.mp4");
    }
    let mut media = MediaDescriptor::video("  https://media.example.com/2.mp4  ");
    media.headers.insert("referer".into(), "https://media.example.com/".into());
    media.headers.insert("Cookie".into(), "example".into());
    media.artwork_url = Some("  https://media.example.com/artwork.png  ".into());
    media.subtitles = vec![
        Subtitle { url: "  https://media.example.com/en.vtt  ".into(), lang: Some("en".into()), label: None },
        Subtitle { url: "http://127.0.0.1/private.vtt".into(), lang: None, label: None },
    ];
    media
}

fn sender_as(sender: SenderKey, command: SenderCommand) -> TestInput {
    TestInput::Sender { sender, command }
}

fn cast_as(sender: SenderKey, url: &str) -> TestInput {
    sender_as(sender, SenderCommand::SetUri(MediaDescriptor::video(url)))
}

fn cast(url: &str) -> TestInput {
    cast_as(SenderKey::Anonymous, url)
}

fn sender(command: SenderCommand) -> TestInput {
    sender_as(SenderKey::Anonymous, command)
}

fn loaded(gen: u64) -> TestInput {
    TestInput::Player(PlayerEvent::Loaded { gen: Gen(gen), duration: Some(Duration::from_secs(60)) })
}

fn replay(steps: Vec<TestInput>) -> World {
    let mut w = World::new();
    for (i, s) in steps.into_iter().enumerate() {
        let _ = w.send(s.clone());
        assert_eq!(w.broken_rule(), None, "step {i} ({s:?}) broke a rule: {w:#?}");
    }
    w
}

// ---- The four bug paths from the model, replayed against the real code ----

#[test]
fn bug_path_screen_matches_state() {
    // phone casts a video → it loads → you press Play → phone casts a new video
    let w = replay(vec![
        cast("https://media.example.com/1.mp4"),
        loaded(1),
        sender(SenderCommand::Play),
        cast("https://media.example.com/2.mp4"),
    ]);
    assert_eq!(w.session.transport_state(), TransportState::Transitioning);
    assert!(!w.player.playing, "the old video must stop when a new one is cast");
}

#[test]
fn bug_path_never_shows_old_cast() {
    // phone casts a video → phone casts a new video → the old video finishes loading
    let w = replay(vec![cast("https://media.example.com/1.mp4"), cast("https://media.example.com/2.mp4"), loaded(1)]);
    assert_eq!(w.player.shown, None);
    assert_eq!(w.session.transport_state(), TransportState::Transitioning);
}

#[test]
fn bug_path_play_is_never_lost() {
    // phone casts a video → you press Play while it loads → it loads
    let w = replay(vec![cast("https://media.example.com/1.mp4"), sender(SenderCommand::Play), loaded(1)]);
    assert_eq!(w.session.transport_state(), TransportState::Playing);
    assert!(w.player.playing);
}

#[test]
fn bug_path_never_stuck_loading() {
    // phone casts a video → the video fails to load
    let w = replay(vec![
        cast("https://media.example.com/1.mp4"),
        TestInput::Player(PlayerEvent::LoadFailed {
            gen: Gen(1),
            error: CastError::with_detail(ErrorCode::NotFound, "404"),
        }),
    ]);
    assert_eq!(w.session.transport_state(), TransportState::Stopped);
    assert!(w.session.playback_status().error.is_some());
}

#[test]
fn play_after_a_failed_load_retries() {
    let mut w = replay(vec![
        cast("https://media.example.com/1.mp4"),
        TestInput::Player(PlayerEvent::LoadFailed {
            gen: Gen(1),
            error: CastError::with_detail(ErrorCode::NotFound, "timeout"),
        }),
        sender(SenderCommand::Play),
    ]);
    assert_eq!(w.session.transport_state(), TransportState::Transitioning);
    w.send(loaded(2)).unwrap();
    assert!(w.player.playing);
}

#[test]
fn unavailable_transport_and_out_of_range_seek_are_refused() {
    let mut w = World::new();
    assert_eq!(w.send(sender(SenderCommand::Play)), Err(PlaybackError::TransitionNotAvailable));
    w.send(cast("https://media.example.com/1.mp4")).unwrap();
    w.send(loaded(1)).unwrap();
    assert_eq!(
        w.send(sender(SenderCommand::Seek { to: Duration::from_secs(600) })),
        Err(PlaybackError::SeekOutOfRange)
    );
}

#[test]
fn a_seek_while_loading_starts_there() {
    // A phone casts, seeks to 0:30 and presses Play before the video has loaded.
    let mut w = replay(vec![
        cast("https://media.example.com/1.mp4"),
        sender(SenderCommand::Seek { to: Duration::from_secs(30) }),
    ]);
    w.send(sender(SenderCommand::Play)).unwrap();
    let before = w.player.clone();
    w.send(loaded(1)).unwrap();
    assert!(w.player.playing);
    assert_ne!(before, w.player);
    assert_eq!(w.session.cast().unwrap().position, Duration::from_secs(30));
}

#[test]
fn a_seek_while_loading_a_live_stream_is_refused() {
    let mut live = MediaDescriptor::video("https://media.example.com/live.m3u8");
    live.delivery = Delivery::Live;
    let mut w = World::new();
    w.send(sender(SenderCommand::SetUri(live))).unwrap();
    assert_eq!(w.send(sender(SenderCommand::Seek { to: Duration::from_secs(5) })), Err(PlaybackError::SeekUnavailable));
}

// ---- Ownership and admission at the enforcing sender boundary ----

#[test]
fn sender_takeover_disconnect_and_communal_control_follow_the_ownership_matrix() {
    let mut w = World::new();
    w.send(cast_as(SenderKey::First, "https://media.example.com/first.mp4")).unwrap();
    assert_eq!(w.send(sender_as(SenderKey::Second, SenderCommand::Pause)), Err(PlaybackError::NotOwner));

    // Admission happens before takeover: an invalid load changes neither playback nor ownership.
    assert_eq!(
        w.send(sender_as(
            SenderKey::Second,
            SenderCommand::SetUri(MediaDescriptor::video("http://127.0.0.1/private.mp4")),
        )),
        Err(PlaybackError::InvalidArgs)
    );
    assert_eq!(w.send(sender_as(SenderKey::Second, SenderCommand::Pause)), Err(PlaybackError::NotOwner));

    // A valid load takes over from any sender and names its sender as the next owner.
    w.send(cast_as(SenderKey::Second, "https://media.example.com/second.mp4")).unwrap();
    assert_eq!(w.send(sender_as(SenderKey::First, SenderCommand::Play)), Err(PlaybackError::NotOwner));

    // A stale owner's disconnect does nothing; the current owner's disconnect
    // releases the still-loading cast to communal control.
    w.send(TestInput::Disconnect(SenderKey::First)).unwrap();
    assert_eq!(w.send(sender_as(SenderKey::First, SenderCommand::Play)), Err(PlaybackError::NotOwner));
    w.send(TestInput::Disconnect(SenderKey::Second)).unwrap();
    w.send(sender_as(SenderKey::First, SenderCommand::Play)).unwrap();
    w.send(loaded(2)).unwrap();
    w.send(sender_as(SenderKey::Second, SenderCommand::Pause)).unwrap();
    w.send(sender(SenderCommand::Play)).unwrap();
    assert_eq!(w.broken_rule(), None);
}

#[test]
fn direct_sender_input_enforces_the_same_boundary() {
    let mut w = World::new();
    w.send(cast_as(SenderKey::First, "https://media.example.com/first.mp4")).unwrap();
    let second = w.senders.owner(SenderKey::Second);

    assert_eq!(
        w.session.handle(Input::Sender { sender: second.clone(), command: SenderCommand::Pause }),
        Err(PlaybackError::NotOwner)
    );
    assert_eq!(
        w.session.handle(Input::Sender {
            sender: second.clone(),
            command: SenderCommand::SetUri(MediaDescriptor::video("http://127.0.0.1/private.mp4")),
        }),
        Err(PlaybackError::InvalidArgs)
    );
    assert_eq!(w.session.owner().cloned(), Some(w.senders.owner(SenderKey::First)));

    w.session
        .handle(Input::Sender {
            sender: second,
            command: SenderCommand::SetUri(MediaDescriptor::video("https://media.example.com/second.mp4")),
        })
        .unwrap();
    assert_eq!(w.session.owner().cloned(), Some(w.senders.owner(SenderKey::Second)));
}

#[test]
fn admission_canonicalizes_media_before_it_reaches_the_player() {
    let mut w = World::new();
    let mut media = MediaDescriptor::video("  https://media.example.com/admitted.mp4  ");
    media.headers.insert("referer".into(), "https://media.example.com/".into());
    media.headers.insert("Cookie".into(), "example".into());
    media.artwork_url = Some("  https://media.example.com/artwork.png  ".into());
    media.subtitles = vec![
        Subtitle { url: "  https://media.example.com/en.vtt  ".into(), lang: Some("en".into()), label: None },
        Subtitle { url: "http://127.0.0.1/private.vtt".into(), lang: None, label: None },
    ];
    w.send(sender_as(SenderKey::First, SenderCommand::SetUri(media))).unwrap();
    let media = &w.session.cast().unwrap().media;
    assert_eq!(media.url, "https://media.example.com/admitted.mp4");
    assert_eq!(media.headers.keys().collect::<Vec<_>>(), ["Referer"], "other headers must be dropped");
    assert_eq!(media.artwork_url.as_deref(), Some("https://media.example.com/artwork.png"));
    assert_eq!(media.subtitles.len(), 1, "the loopback subtitle must be dropped");
    assert_eq!(media.subtitles[0].url, "https://media.example.com/en.vtt");
    assert_eq!(media.subtitles[0].lang.as_deref(), Some("en"));
    assert_eq!(w.broken_rule(), None);
}

// ---- The three bugs found by the end-to-end model (models/system) ----

#[test]
fn a_screen_press_on_a_replaced_cast_is_dropped() {
    // The screen still shows video 1; a phone casts video 2; your seek on
    // video 1 must not move video 2.
    let mut w =
        replay(vec![cast("https://media.example.com/1.mp4"), loaded(1), cast("https://media.example.com/2.mp4")]);
    let before = w.session.phase().clone();
    let stale = ScreenCommand { gen: Gen(1), command: ScreenAction::Seek { to: Duration::from_secs(40) } };
    let out = w.session.handle(Input::Screen(stale)).unwrap();
    assert_eq!(out, Outcome::default());
    assert_eq!(w.session.phase(), &before);
    // The same press on the cast shown goes through.
    w.send(loaded(2)).unwrap();
    let fresh = ScreenCommand { gen: Gen(2), command: ScreenAction::Seek { to: Duration::from_secs(40) } };
    assert_eq!(
        w.session.handle(Input::Screen(fresh)).unwrap().commands,
        vec![PlayerCommand::Seek { to: Duration::from_secs(40) }]
    );
}

#[test]
fn play_after_the_player_closed_loads_again() {
    // mpv quits at the end of a video, or you close its window; a later Play
    // must open the video again, not go to a player that is gone.
    let mut w = replay(vec![cast("https://media.example.com/1.mp4"), sender(SenderCommand::Play), loaded(1)]);
    w.send(TestInput::Player(PlayerEvent::Closed { gen: Gen(1) })).unwrap();
    assert_eq!(w.session.transport_state(), TransportState::Stopped);
    let out = w.session.sender_command(SenderOwner::Anonymous, SenderCommand::Play).unwrap();
    assert!(matches!(out.commands.as_slice(), [PlayerCommand::Load { gen: Gen(2), .. }]), "{out:?}");
}

#[test]
fn stopping_a_load_also_releases_the_player() {
    // The player can finish loading just before the Stop reaches it. Told only to stop,
    // it would rewind and keep the media (and its download) for a cast with nothing loaded.
    let mut w = replay(vec![cast("https://media.example.com/1.mp4"), sender(SenderCommand::Play)]);
    let out = w.send(sender(SenderCommand::Stop)).unwrap();
    assert_eq!(out.commands, [PlayerCommand::Stop, PlayerCommand::Close]);
    w.send(loaded(1)).unwrap();
    assert_eq!(w.session.transport_state(), TransportState::Stopped);
}

#[test]
fn the_end_of_a_video_also_stops_the_player() {
    // A Play sent just before the end can reach the player after it (and a
    // browser restarts an ended video on play()): the core sends Stop on Ended.
    let mut w = replay(vec![cast("https://media.example.com/1.mp4"), sender(SenderCommand::Play), loaded(1)]);
    let out = w.session.handle(Input::Player(PlayerEvent::Ended { gen: Gen(1) })).unwrap();
    assert_eq!(out.commands, vec![PlayerCommand::Stop]);
    assert_eq!(w.session.transport_state(), TransportState::Stopped);
    w.player.playing = false;
}

#[test]
fn a_video_that_ends_while_paused_plays_again_from_the_start() {
    // A Pause crosses the end of the video, or a paused video is sought to its end.
    // The player stands at the end, where Play alone does nothing.
    let mut w = replay(vec![
        cast("https://media.example.com/1.mp4"),
        sender(SenderCommand::Play),
        loaded(1),
        sender(SenderCommand::Pause),
        sender(SenderCommand::Seek { to: Duration::from_secs(60) }),
        TestInput::Player(PlayerEvent::Ended { gen: Gen(1) }),
    ]);
    assert_eq!(w.session.transport_state(), TransportState::PausedPlayback, "a pause stays a pause");
    let out = w.send(sender(SenderCommand::Play)).unwrap();
    assert_eq!(out.commands, [PlayerCommand::Seek { to: Duration::ZERO }, PlayerCommand::Play]);
    assert_eq!(w.session.cast().unwrap().position, Duration::ZERO);
    assert_eq!(w.broken_rule(), None);

    // Sought away from the end first, it plays from there.
    w.send(sender(SenderCommand::Pause)).unwrap();
    w.send(TestInput::Player(PlayerEvent::Ended { gen: Gen(1) })).unwrap();
    w.send(sender(SenderCommand::Seek { to: Duration::from_secs(5) })).unwrap();
    assert_eq!(w.send(sender(SenderCommand::Play)).unwrap().commands, [PlayerCommand::Play]);
}

// ---- Position reports that were on their way when the position changed ----

fn at(gen: u64, secs: u64) -> TestInput {
    TestInput::Player(PlayerEvent::Progress { gen: Gen(gen), position: Duration::from_secs(secs), duration: None })
}

fn position(w: &World) -> u64 {
    w.session.playback_status().position.as_secs()
}

#[test]
fn a_late_report_does_not_undo_a_seek_a_stop_or_the_end() {
    let seek = |to| sender(SenderCommand::Seek { to: Duration::from_secs(to) });
    let mut w =
        replay(vec![cast("https://media.example.com/1.mp4"), sender(SenderCommand::Play), loaded(1), at(1, 30)]);
    // Scrubbing: the report of an earlier seek arrives after the next one was sent.
    for input in [seek(7), seek(12), at(1, 7)] {
        w.send(input).unwrap();
    }
    assert_eq!(position(&w), 12);
    w.send(at(1, 13)).unwrap();
    assert_eq!(position(&w), 13, "it landed, and reports count again");
    w.send(at(1, 14)).unwrap();
    assert_eq!(position(&w), 14);

    w.send(sender(SenderCommand::Stop)).unwrap();
    w.send(at(1, 15)).unwrap();
    assert_eq!(position(&w), 0, "a stopped video is at its start");
    w.send(sender(SenderCommand::Play)).unwrap();
    w.send(at(1, 1)).unwrap();
    assert_eq!(position(&w), 1);

    w.send(TestInput::Player(PlayerEvent::Ended { gen: Gen(1) })).unwrap();
    w.send(at(1, 59)).unwrap();
    assert_eq!(position(&w), 0);
}

#[test]
fn a_player_that_lands_elsewhere_is_believed() {
    // Not every source can go exactly where it was sent. Two reports, and the phone hears where it is.
    let mut w = replay(vec![cast("https://media.example.com/1.mp4"), sender(SenderCommand::Play), loaded(1)]);
    w.send(sender(SenderCommand::Seek { to: Duration::from_secs(40) })).unwrap();
    for (report, shown) in [(20, 40), (21, 40), (22, 22), (23, 23)] {
        w.send(at(1, report)).unwrap();
        assert_eq!(position(&w), shown);
    }
}

// ---- Exhaustive check, like TLC but over the real code ----

#[test]
fn every_input_sequence_keeps_the_rules() {
    // Sender identity multiplies the input alphabet but barely multiplies the
    // reachable state: non-owner transport commands are verified as refusals
    // and never become successors. Depth 14 keeps the same transport coverage
    // as the original identity-less search at a practical local runtime.
    const DEPTH: usize = 14;
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut stack = vec![(World::new(), DEPTH, Vec::<TestInput>::new())];
    let mut explored = 0usize;
    while let Some((w, left, path)) = stack.pop() {
        explored += 1;
        if let Some(rule) = w.broken_rule() {
            panic!("{rule} breaks after {} steps:\n{path:#?}", path.len());
        }
        if left == 0 {
            continue;
        }
        let key = w.key();
        if seen.get(&key).is_some_and(|&l| l >= left) {
            continue;
        }
        seen.insert(key, left);
        for input in w.inputs() {
            let mut next = w.clone();
            if next.send(input.clone()).is_ok() {
                let mut p = path.clone();
                p.push(input);
                stack.push((next, left - 1, p));
            }
        }
    }
    eprintln!("explored {explored} steps, {} distinct states", seen.len());
    assert!(seen.len() > 20, "the search should reach many states");
}

fn press(gen: u64, command: ScreenAction) -> TestInput {
    TestInput::Screen(ScreenCommand { gen: Gen(gen), command })
}

#[test]
fn the_back_button_returns_to_waiting_and_stops_the_player() {
    let mut w = replay(vec![cast_as(SenderKey::First, "https://media.example.com/1.mp4"), loaded(1)]);
    let out = w.send(press(1, ScreenAction::Close)).unwrap();
    assert_eq!(out.commands, vec![PlayerCommand::Stop, PlayerCommand::Close]);
    assert!(out.changed, "phones see the media go away");
    assert_eq!(w.session.phase(), &Phase::Idle);
    assert_eq!(w.session.owner(), None, "closing the cast clears ownership");
    assert_eq!(w.broken_rule(), None);
    // Nothing to stop the second time.
    assert!(w.send(press(1, ScreenAction::Close)).unwrap().commands.is_empty());
}

#[test]
fn download_speed_follows_the_cast_and_clears_when_unavailable() {
    let mut w = replay(vec![cast("https://media.example.com/1.mp4"), sender(SenderCommand::Play), loaded(1)]);
    let sample = |gen, bps| Input::Player(PlayerEvent::DownloadSpeed { gen: Gen(gen), bps });
    let speed = |s: &Session| serde_json::to_value(s.view()).unwrap().get("downloadBps").cloned();
    w.session.handle(sample(1, Some(800_000))).unwrap();
    assert_eq!(speed(&w.session), Some(serde_json::json!(800_000)));
    w.session.handle(sample(1, None)).unwrap();
    assert_eq!(speed(&w.session), None);
    w.session.handle(sample(1, Some(800_000))).unwrap();
    w.send(cast("https://media.example.com/2.mp4")).unwrap();
    w.send(sender(SenderCommand::Play)).unwrap();
    w.send(loaded(2)).unwrap();
    w.session.handle(sample(1, Some(800_000))).unwrap();
    assert_eq!(speed(&w.session), None);
}

#[test]
fn speed_and_tracks_are_set_on_loaded_media() {
    let mut w = replay(vec![cast("https://media.example.com/1.mp4"), loaded(1)]);
    let out = w.send(press(1, ScreenAction::SetRate { rate: 1.5 })).unwrap();
    assert_eq!(out.commands, vec![PlayerCommand::SetRate { rate: 1.5 }]);
    assert_eq!(w.session.cast().unwrap().rate, 1.5);
    assert_eq!(w.send(press(1, ScreenAction::SetRate { rate: 9.0 })), Err(PlaybackError::InvalidArgs));

    let track = |id: &str, selected| MediaTrack {
        id: id.into(),
        kind: TrackKind::Audio,
        label: None,
        lang: None,
        codec: None,
        width: None,
        height: None,
        bitrate_bps: None,
        channels: None,
        selected,
    };
    w.session
        .handle(Input::Player(PlayerEvent::Tracks { gen: Gen(1), tracks: vec![track("1", true), track("2", false)] }))
        .unwrap();
    let pick = ScreenAction::SelectTrack { kind: TrackKind::Audio, id: Some("2".into()) };
    let out = w.send(press(1, pick)).unwrap();
    assert_eq!(out.commands, vec![PlayerCommand::SelectTrack { kind: TrackKind::Audio, id: Some("2".into()) }]);
    let selected: Vec<_> = w.session.cast().unwrap().tracks.iter().map(|t| t.selected).collect();
    assert_eq!(selected, [false, true]);
}

#[test]
fn a_new_cast_plays_at_normal_speed() {
    let mut w = replay(vec![cast("https://media.example.com/1.mp4"), loaded(1)]);
    w.send(press(1, ScreenAction::SetRate { rate: 2.0 })).unwrap();
    w.send(cast("https://media.example.com/2.mp4")).unwrap();
    assert_eq!(w.session.cast().unwrap().rate, 1.0);
}
