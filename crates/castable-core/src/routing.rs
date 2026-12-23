//! Retry decisions for adapters driving the existing player command/event seam.
//! These values stay inside the receiver, separate from the wire protocol.

use crate::{CastError, ErrorCode, Gen};
use std::collections::VecDeque;

/// Whether the adapter can open the source again without changing its behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replayability {
    Replayable,
    UnknownOrSingleUse,
}

/// A provider's diagnosis for retry purposes. A generic player or origin
/// error must stay terminal even when it uses the display code Unsupported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    ConfirmedUnsupportedFormat,
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attempt<R> {
    pub cast: Gen,
    pub route: R,
}

/// One-shot authorization for the existing receiver to reload this cast.
/// Constructed only after the plan approves an automatic retry.
#[derive(Debug, PartialEq, Eq)]
pub struct RouteRetry(Gen);

impl RouteRetry {
    pub(crate) fn cast(self) -> Gen {
        self.0
    }
}

#[derive(Debug, PartialEq)]
pub enum RouteFailure<R> {
    /// This event belonged to a previous attempt or a cancelled cast.
    Stale,
    /// The receiver emits Stop and Load when the permit is submitted. Route
    /// Stop to the old provider (including cleanup), then Load to the next.
    Retry { stop: Attempt<R>, load: Attempt<R>, permit: RouteRetry },
    /// Clean up this provider and forward the original failure. The normal
    /// session may also issue Stop; discard it if that provider is gone.
    Terminal { stop: Attempt<R>, error: CastError },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoEligibleRoute;

/// One cast's ordered route attempts. Build a fresh plan for an explicit retry
/// or replacement cast, using the new session generation.
pub struct RouteAttempts<R> {
    cast: Gen,
    replayability: Replayability,
    active: Option<Attempt<R>>,
    remaining: VecDeque<R>,
    started: bool,
}

impl<R: Copy + Eq> RouteAttempts<R> {
    pub fn begin(
        cast: Gen,
        replayability: Replayability,
        eligible: impl IntoIterator<Item = R>,
    ) -> Result<Self, NoEligibleRoute> {
        let mut unique = VecDeque::new();
        for route in eligible {
            if !unique.contains(&route) {
                unique.push_back(route);
            }
        }
        let route = unique.pop_front().ok_or(NoEligibleRoute)?;
        Ok(Self { cast, replayability, active: Some(Attempt { cast, route }), remaining: unique, started: false })
    }

    pub fn active(&self) -> Option<Attempt<R>> {
        self.active
    }

    pub fn accepts(&self, event: Attempt<R>) -> bool {
        self.active == Some(event)
    }

    /// Report actual playback. Ready, a requested Play and a seek to a nonzero
    /// position do not by themselves prove that playback started.
    pub fn started(&mut self, event: Attempt<R>) {
        if self.accepts(event) {
            self.started = true;
        }
    }

    /// Invalidate the token before the adapter stops the provider.
    pub fn cancel(&mut self) -> Option<Attempt<R>> {
        self.remaining.clear();
        self.active.take()
    }

    pub fn failed(&mut self, event: Attempt<R>, kind: FailureKind, error: CastError) -> RouteFailure<R> {
        if !self.accepts(event) {
            return RouteFailure::Stale;
        }
        if !self.started
            && self.replayability == Replayability::Replayable
            && kind == FailureKind::ConfirmedUnsupportedFormat
            && error.code == ErrorCode::Unsupported
        {
            if let Some(route) = self.remaining.pop_front() {
                let load = Attempt { cast: self.cast, route };
                self.active = Some(load);
                return RouteFailure::Retry { stop: event, load, permit: RouteRetry(event.cast) };
            }
        }
        self.cancel();
        RouteFailure::Terminal { stop: event, error }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eligible_routes_are_tried_once_and_old_events_are_ignored() {
        let mut routes = RouteAttempts::begin(Gen(1), Replayability::Replayable, ["first", "first", "second"]).unwrap();
        let first = routes.active().unwrap();
        let second = Attempt { cast: Gen(1), route: "second" };
        let unsupported = || CastError::new(ErrorCode::Unsupported);
        assert_eq!(
            routes.failed(first, FailureKind::ConfirmedUnsupportedFormat, unsupported()),
            RouteFailure::Retry { stop: first, load: second, permit: RouteRetry(first.cast) }
        );
        assert!(!routes.accepts(first));
        routes.started(first);
        assert_eq!(routes.failed(first, FailureKind::ConfirmedUnsupportedFormat, unsupported()), RouteFailure::Stale);
        assert_eq!(
            routes.failed(second, FailureKind::ConfirmedUnsupportedFormat, unsupported()),
            RouteFailure::Terminal { stop: second, error: unsupported() }
        );
        assert_eq!(routes.active(), None);
    }

    #[test]
    fn the_existing_session_seam_keeps_a_ready_cast_waiting_for_play() {
        use crate::{Input, MediaDescriptor, PlayerCommand, PlayerEvent, SenderCommand, SenderOwner, Session};

        let mut session = Session::new();
        let media = MediaDescriptor::video("https://media.example.com/movie.mp4");
        let load = session.sender_command(SenderOwner::Anonymous, SenderCommand::SetUri(media)).unwrap();
        let [PlayerCommand::Load { gen, .. }] = load.commands.as_slice() else {
            panic!("expected one Load");
        };
        let mut routes = RouteAttempts::begin(*gen, Replayability::Replayable, [1, 2]).unwrap();
        let first = routes.active().unwrap();
        let ready = PlayerEvent::Loaded { gen: first.cast, duration: None };
        assert!(routes.accepts(first));
        session.handle(Input::Player(PlayerEvent::Seekability { gen: first.cast, seekable: false })).unwrap();
        assert!(session.handle(Input::Player(ready)).unwrap().commands.is_empty());

        let play = session.sender_command(SenderOwner::Anonymous, SenderCommand::Play).unwrap();
        assert!(matches!(play.commands.as_slice(), [PlayerCommand::Play]));
        // A Play command requests start. Until the provider confirms that it
        // actually started, an eligible failure can still select the next route.
        let error = CastError::new(ErrorCode::Unsupported);
        let RouteFailure::Retry { stop, load, permit } =
            routes.failed(first, FailureKind::ConfirmedUnsupportedFormat, error)
        else {
            panic!("expected one retry");
        };
        assert_eq!(stop, first);
        assert_eq!(load, Attempt { cast: first.cast, route: 2 });
        let retry = session.retry_route(permit);
        assert!(matches!(retry.commands.as_slice(), [PlayerCommand::Stop, PlayerCommand::Load { gen, .. }]
            if *gen == first.cast));
        assert!(!session.cast().unwrap().can_seek());
        session.handle(Input::Player(PlayerEvent::Seekability { gen: first.cast, seekable: true })).unwrap();
        assert!(session.cast().unwrap().can_seek());
        let replacement_ready = PlayerEvent::Loaded { gen: first.cast, duration: None };
        let ready = session.handle(Input::Player(replacement_ready)).unwrap();
        assert!(matches!(ready.commands.as_slice(), [PlayerCommand::Play]));
    }

    #[test]
    fn a_retry_keeps_where_an_unfinished_video_continued() {
        use crate::{Input, MediaDescriptor, PlayerCommand, PlayerEvent, ResumePoint};
        use crate::{SenderCommand, SenderOwner, Session};
        use std::time::Duration;

        let url = "https://media.example.com/movie.mp4";
        let (length, at) = (Duration::from_secs(600), Duration::from_secs(200));
        let mut session = Session::new();
        let point = ResumePoint { title: "Movie".into(), url: Some(url.into()), duration: length, position: at };
        session.set_resume_points(vec![point]);
        session.sender_command(SenderOwner::Anonymous, SenderCommand::SetUri(MediaDescriptor::video(url))).unwrap();
        let gen = session.cast().unwrap().gen;
        let loaded = || Input::Player(PlayerEvent::Loaded { gen, duration: Some(length) });
        session.handle(loaded()).unwrap();
        // The screen forgetting its points meanwhile doesn't lose the place.
        session.set_resume_points(Vec::new());
        session.retry_route(RouteRetry(gen));
        assert_eq!(session.handle(loaded()).unwrap().commands, [PlayerCommand::Seek { to: at }]);
        assert_eq!(serde_json::to_value(session.view()).unwrap()["resumedFromSecs"], 200.0);
    }

    #[test]
    fn stop_invalidates_a_queued_retry_even_when_the_ready_cast_keeps_its_generation() {
        use crate::{
            Input, MediaDescriptor, PlayerEvent, ScreenAction, ScreenCommand, SenderCommand, SenderOwner, Session,
        };

        for via_screen in [false, true] {
            let mut session = Session::new();
            let media = MediaDescriptor::video("https://media.example.com/waiting.mp4");
            session.sender_command(SenderOwner::Anonymous, SenderCommand::SetUri(media)).unwrap();
            let gen = session.cast().unwrap().gen;
            session.handle(Input::Player(PlayerEvent::Loaded { gen, duration: None })).unwrap();
            let mut routes = RouteAttempts::begin(gen, Replayability::Replayable, [1, 2]).unwrap();
            let failed = routes.active().unwrap();
            let RouteFailure::Retry { permit, .. } =
                routes.failed(failed, FailureKind::ConfirmedUnsupportedFormat, CastError::new(ErrorCode::Unsupported))
            else {
                panic!("expected one retry");
            };
            if via_screen {
                session.handle(Input::Screen(ScreenCommand { gen, command: ScreenAction::Stop })).unwrap();
            } else {
                session.sender_command(SenderOwner::Anonymous, SenderCommand::Stop).unwrap();
            }
            assert_eq!(session.cast().unwrap().gen, gen);
            assert!(session.retry_route(permit).commands.is_empty());
        }
    }

    #[test]
    fn terminal_failure_types_and_non_replayable_sources_never_reroute() {
        for (replayability, kind, code) in [
            (Replayability::UnknownOrSingleUse, FailureKind::ConfirmedUnsupportedFormat, ErrorCode::Unsupported),
            (Replayability::Replayable, FailureKind::Terminal, ErrorCode::Unsupported),
            (Replayability::Replayable, FailureKind::Terminal, ErrorCode::Forbidden),
            (Replayability::Replayable, FailureKind::Terminal, ErrorCode::PlayerMissing),
            (Replayability::Replayable, FailureKind::Terminal, ErrorCode::MediaLoadFailed),
        ] {
            let mut routes = RouteAttempts::begin(Gen(1), replayability, [1, 2]).unwrap();
            let first = routes.active().unwrap();
            let error = CastError::new(code);
            assert_eq!(routes.failed(first, kind, error.clone()), RouteFailure::Terminal { stop: first, error });
            assert_eq!(routes.cancel(), None);
        }
    }

    #[test]
    fn after_start_an_unsupported_failure_requires_an_explicit_new_cast() {
        let mut routes = RouteAttempts::begin(Gen(1), Replayability::Replayable, [1, 2]).unwrap();
        let first = routes.active().unwrap();
        routes.started(first);
        let error = CastError::new(ErrorCode::Unsupported);
        assert_eq!(
            routes.failed(first, FailureKind::ConfirmedUnsupportedFormat, error.clone()),
            RouteFailure::Terminal { stop: first, error }
        );
        let mut retry = RouteAttempts::begin(Gen(2), Replayability::Replayable, [1, 2]).unwrap();
        assert!(!retry.accepts(first));
        assert_eq!(
            retry.failed(first, FailureKind::ConfirmedUnsupportedFormat, CastError::new(ErrorCode::Unsupported)),
            RouteFailure::Stale
        );
        assert_eq!(retry.cancel(), Some(Attempt { cast: Gen(2), route: 1 }));
        assert!(retry.active().is_none());
        assert!(matches!(RouteAttempts::<u8>::begin(Gen(3), Replayability::Replayable, []), Err(NoEligibleRoute)));
    }
}
