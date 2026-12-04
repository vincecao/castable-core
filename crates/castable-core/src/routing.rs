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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attempt<R> {
    pub cast: Gen,
    pub route: R,
}

#[derive(Debug, PartialEq)]
pub enum RouteFailure<R> {
    /// This event belonged to a previous attempt or a cancelled cast.
    Stale,
    /// The adapter must stop the old provider before applying Load to the next.
    Retry { stop: Attempt<R>, load: Attempt<R> },
    /// Forward the existing load failure after cleaning up the provider.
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

    pub fn failed(&mut self, event: Attempt<R>, error: CastError) -> RouteFailure<R> {
        if !self.accepts(event) {
            return RouteFailure::Stale;
        }
        if !self.started && self.replayability == Replayability::Replayable && error.code == ErrorCode::Unsupported {
            if let Some(route) = self.remaining.pop_front() {
                let load = Attempt { cast: self.cast, route };
                self.active = Some(load);
                return RouteFailure::Retry { stop: event, load };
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
        assert_eq!(routes.failed(first, unsupported()), RouteFailure::Retry { stop: first, load: second });
        assert!(!routes.accepts(first));
        routes.started(first);
        assert_eq!(routes.failed(first, unsupported()), RouteFailure::Stale);
        assert_eq!(routes.failed(second, unsupported()), RouteFailure::Terminal { stop: second, error: unsupported() });
        assert_eq!(routes.active(), None);
    }

    #[test]
    fn the_existing_session_seam_keeps_a_ready_cast_waiting_for_play() {
        use crate::{Input, MediaDescriptor, PlayerCommand, PlayerEvent, SenderCommand, Session};

        let mut session = Session::new();
        let media = MediaDescriptor::video("https://media.example.com/movie.mp4");
        let load = session.handle(Input::Sender(SenderCommand::SetUri(media))).unwrap();
        let [PlayerCommand::Load { gen, .. }] = load.commands.as_slice() else {
            panic!("expected one Load");
        };
        let mut routes = RouteAttempts::begin(*gen, Replayability::Replayable, [1, 2]).unwrap();
        let first = routes.active().unwrap();
        let ready = PlayerEvent::Loaded { gen: first.cast, duration: None };
        assert!(routes.accepts(first));
        assert!(session.handle(Input::Player(ready)).unwrap().commands.is_empty());

        let play = session.handle(Input::Sender(SenderCommand::Play)).unwrap();
        assert!(matches!(play.commands.as_slice(), [PlayerCommand::Play]));
        // A Play command requests start. Until the provider confirms that it
        // actually started, an eligible failure can still select the next route.
        let error = CastError::new(ErrorCode::Unsupported);
        assert_eq!(
            routes.failed(first, error),
            RouteFailure::Retry { stop: first, load: Attempt { cast: first.cast, route: 2 } }
        );
        let retry = session.retry_route(first.cast);
        assert!(matches!(retry.commands.as_slice(), [PlayerCommand::Stop, PlayerCommand::Load { gen, .. }]
            if *gen == first.cast));
        let replacement_ready = PlayerEvent::Loaded { gen: first.cast, duration: None };
        let ready = session.handle(Input::Player(replacement_ready)).unwrap();
        assert!(matches!(ready.commands.as_slice(), [PlayerCommand::Play]));
    }

    #[test]
    fn terminal_failure_types_and_non_replayable_sources_never_reroute() {
        for (replayability, code) in [
            (Replayability::UnknownOrSingleUse, ErrorCode::Unsupported),
            (Replayability::Replayable, ErrorCode::Forbidden),
            (Replayability::Replayable, ErrorCode::PlayerMissing),
            (Replayability::Replayable, ErrorCode::MediaLoadFailed),
        ] {
            let mut routes = RouteAttempts::begin(Gen(1), replayability, [1, 2]).unwrap();
            let first = routes.active().unwrap();
            let error = CastError::new(code);
            assert_eq!(routes.failed(first, error.clone()), RouteFailure::Terminal { stop: first, error });
            assert_eq!(routes.cancel(), None);
        }
    }

    #[test]
    fn after_start_an_unsupported_failure_requires_an_explicit_new_cast() {
        let mut routes = RouteAttempts::begin(Gen(1), Replayability::Replayable, [1, 2]).unwrap();
        let first = routes.active().unwrap();
        routes.started(first);
        let error = CastError::new(ErrorCode::Unsupported);
        assert_eq!(routes.failed(first, error.clone()), RouteFailure::Terminal { stop: first, error });
        let mut retry = RouteAttempts::begin(Gen(2), Replayability::Replayable, [1, 2]).unwrap();
        assert!(!retry.accepts(first));
        assert_eq!(retry.failed(first, CastError::new(ErrorCode::Unsupported)), RouteFailure::Stale);
        assert_eq!(retry.cancel(), Some(Attempt { cast: Gen(2), route: 1 }));
        assert!(retry.active().is_none());
        assert!(matches!(RouteAttempts::<u8>::begin(Gen(3), Replayability::Replayable, []), Err(NoEligibleRoute)));
    }
}
