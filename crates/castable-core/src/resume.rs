//! Where a video stopped, and whether a new cast is that video again.
//!
//! The receiver's screen keeps the points on the device and hands them back
//! ([`crate::Session::set_resume_points`]); the rules are here.

use crate::descriptor::{Delivery, MediaDescriptor};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Less than this watched is not worth coming back to.
pub(crate) const MIN_WATCHED: Duration = Duration::from_secs(30);
/// The end margin: the larger of this and a twentieth of the video (credits).
const MIN_REMAINING: Duration = Duration::from_secs(30);
/// Two casts of one video may report slightly different lengths.
const SAME_LENGTH: Duration = Duration::from_secs(2);

/// A video left unfinished, as the screen stored it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumePoint {
    /// The title the view showed for it.
    pub title: String,
    /// Its address, when the screen could keep one.
    #[serde(default)]
    pub url: Option<String>,
    #[serde(rename = "durationSecs", with = "crate::time::secs")]
    pub duration: Duration,
    #[serde(rename = "positionSecs", with = "crate::time::secs")]
    pub position: Duration,
}

/// The kept position moves in these steps, so a view changes (and the screen
/// saves) only now and then while the video plays.
const STEP_SECS: u64 = 10;

/// What the screen should remember about the video as it plays now.
/// Mirrors `StoppingPoint` in `packages/protocol`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum StoppingPoint {
    /// Continue from here.
    Unfinished {
        #[serde(rename = "positionSecs", with = "crate::time::secs")]
        position: Duration,
    },
    /// Watched to the end: forget any stored point.
    Finished,
}

impl StoppingPoint {
    /// `None` this early in a video: whatever was stored before still stands.
    pub(crate) fn at(position: Duration, duration: Duration) -> Option<Self> {
        let margin = MIN_REMAINING.max(duration / 20);
        if position < MIN_WATCHED {
            None
        } else if duration.saturating_sub(position) <= margin {
            Some(Self::Finished)
        } else {
            Some(Self::Unfinished { position: Duration::from_secs(position.as_secs() / STEP_SECS * STEP_SECS) })
        }
    }
}

/// Where to start `media`, if it is one of the unfinished videos. A sender's
/// address can expire and change between casts, so the title stands in for it;
/// the length must agree either way. Only a title the sender gave counts: a
/// file name such as `index` is shared by unrelated streams.
pub(crate) fn find(points: &[ResumePoint], media: &MediaDescriptor, duration: Duration) -> Option<Duration> {
    // A sender that names a start position has already chosen.
    if !matches!(media.delivery, Delivery::OnDemand { start_at_secs: None }) {
        return None;
    }
    let title = media.title.as_deref().map(str::trim).filter(|title| !title.is_empty());
    let same_length = |point: &&ResumePoint| point.duration.abs_diff(duration) <= SAME_LENGTH;
    let by_url = points.iter().filter(same_length).find(|point| point.url.as_deref() == Some(media.url.as_str()));
    let point =
        by_url.or_else(|| points.iter().filter(same_length).find(|point| Some(point.title.as_str()) == title))?;
    match StoppingPoint::at(point.position, duration)? {
        StoppingPoint::Unfinished { position } => Some(position),
        StoppingPoint::Finished => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Gen, Input, PlayerCommand, PlayerEvent, SenderCommand, SenderOwner, Session};

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn film(url: &str, title: &str) -> MediaDescriptor {
        MediaDescriptor { title: Some(title.into()), ..MediaDescriptor::video(url) }
    }

    fn point(url: Option<&str>, position: u64) -> ResumePoint {
        ResumePoint {
            title: "Example Film".into(),
            url: url.map(Into::into),
            duration: secs(600),
            position: secs(position),
        }
    }

    fn sender(session: &mut Session, command: SenderCommand) {
        session.sender_command(SenderOwner::Anonymous, command).unwrap();
    }

    fn loaded(session: &mut Session, gen: u64, length: u64) -> Vec<PlayerCommand> {
        let event = PlayerEvent::Loaded { gen: Gen(gen), duration: Some(secs(length)) };
        session.handle(Input::Player(event)).unwrap().commands
    }

    fn view(session: &Session) -> serde_json::Value {
        serde_json::to_value(session.view()).unwrap()
    }

    fn cast(points: Vec<ResumePoint>, media: MediaDescriptor) -> Session {
        let mut session = Session::new();
        session.set_resume_points(points);
        sender(&mut session, SenderCommand::SetUri(media));
        sender(&mut session, SenderCommand::Play);
        session
    }

    #[test]
    fn a_repeat_cast_continues_even_at_a_new_address() {
        let new_address = film("http://192.0.2.10/b.mp4?token=2", "Example Film");
        let mut session = cast(vec![point(Some("http://192.0.2.10/a.mp4"), 200)], new_address);
        assert_eq!(loaded(&mut session, 1, 601), [PlayerCommand::Seek { to: secs(200) }, PlayerCommand::Play]);
        assert_eq!(view(&session)["resumedFromSecs"], 200.0);
        sender(&mut session, SenderCommand::Seek { to: Duration::ZERO });
        assert!(view(&session).get("resumedFromSecs").is_none());
    }

    #[test]
    fn a_replay_after_the_end_no_longer_offers_to_start_over() {
        let mut session = cast(vec![point(None, 200)], film("http://192.0.2.10/a.mp4", "Example Film"));
        loaded(&mut session, 1, 600);
        session.handle(Input::Player(PlayerEvent::Ended { gen: Gen(1) })).unwrap();
        assert!(view(&session).get("resumedFromSecs").is_none());
        sender(&mut session, SenderCommand::Play);
        assert!(view(&session).get("resumedFromSecs").is_none());
    }

    #[test]
    fn another_video_and_a_senders_own_position_are_left_alone() {
        let same_name = film("http://192.0.2.10/a.mp4", "Example Film");
        let mut session = cast(vec![point(None, 200)], same_name.clone());
        assert_eq!(loaded(&mut session, 1, 900), [PlayerCommand::Play]);

        let mut session = cast(vec![point(None, 200)], same_name);
        sender(&mut session, SenderCommand::Seek { to: Duration::ZERO });
        assert_eq!(loaded(&mut session, 1, 600), [PlayerCommand::Play]);
    }

    #[test]
    fn unrelated_streams_sharing_a_file_name_are_not_one_video() {
        let stored = ResumePoint { title: "index".into(), ..point(None, 200) };
        let mut session = cast(vec![stored], MediaDescriptor::video("http://192.0.2.10/other/index.mp4"));
        assert_eq!(loaded(&mut session, 1, 600), [PlayerCommand::Play]);
    }

    fn repeat_cast() -> Session {
        cast(vec![point(None, 200)], film("http://192.0.2.10/a.mp4", "Example Film"))
    }

    fn player(session: &mut Session, event: PlayerEvent) -> Vec<PlayerCommand> {
        session.handle(Input::Player(event)).unwrap().commands
    }

    fn progress(at: u64, length: Option<u64>) -> PlayerEvent {
        PlayerEvent::Progress { gen: Gen(1), position: secs(at), duration: length.map(secs) }
    }

    #[test]
    fn a_length_reported_late_still_continues_unless_already_watching() {
        for unknown in [None, Some(Duration::ZERO)] {
            let mut session = repeat_cast();
            player(&mut session, PlayerEvent::Loaded { gen: Gen(1), duration: unknown });
            assert_eq!(player(&mut session, progress(1, None)), []);
            assert_eq!(player(&mut session, progress(2, Some(600))), [PlayerCommand::Seek { to: secs(200) }]);
            assert_eq!(view(&session)["resumedFromSecs"], 200.0);
            assert_eq!(player(&mut session, progress(201, Some(600))), []);
        }

        let mut session = repeat_cast();
        player(&mut session, PlayerEvent::Loaded { gen: Gen(1), duration: None });
        assert_eq!(player(&mut session, progress(30, Some(600))), []);
    }

    #[test]
    fn a_length_of_zero_is_unknown_not_finished() {
        let mut session = repeat_cast();
        player(&mut session, PlayerEvent::Loaded { gen: Gen(1), duration: Some(Duration::ZERO) });
        player(&mut session, progress(60, Some(0)));
        assert!(view(&session).get("stoppingPoint").is_none());
    }

    #[test]
    fn media_found_unseekable_after_loading_did_not_continue() {
        let mut session = repeat_cast();
        loaded(&mut session, 1, 600);
        player(&mut session, PlayerEvent::Seekability { gen: Gen(1), seekable: false });
        assert!(view(&session).get("resumedFromSecs").is_none());
        assert_eq!(view(&session)["positionSecs"], 0.0);
    }

    #[test]
    fn a_scrub_within_the_cache_is_a_chosen_position() {
        let mut session = repeat_cast();
        player(&mut session, PlayerEvent::Loaded { gen: Gen(1), duration: None });
        player(&mut session, PlayerEvent::Seekability { gen: Gen(1), seekable: false });
        let ranges = vec![crate::BufferedRange { start: secs(0), end: secs(20) }];
        player(&mut session, PlayerEvent::BufferedSeekRanges { gen: Gen(1), ranges });
        player(&mut session, progress(2, None));
        let scrub = crate::ScreenAction::SeekBuffered { from: secs(2), to: secs(10) };
        let press = crate::ScreenCommand { gen: Gen(1), command: scrub };
        assert_eq!(session.handle(Input::Screen(press)).unwrap().commands.len(), 1);
        player(&mut session, PlayerEvent::Seekability { gen: Gen(1), seekable: true });
        assert_eq!(player(&mut session, progress(10, Some(600))), []);
    }

    #[test]
    fn a_player_closed_before_loading_still_continues_when_reopened() {
        let mut session = repeat_cast();
        player(&mut session, PlayerEvent::Closed { gen: Gen(1) });
        sender(&mut session, SenderCommand::Play);
        assert_eq!(loaded(&mut session, 2, 600), [PlayerCommand::Seek { to: secs(200) }, PlayerCommand::Play]);

        // A sender's own seek still stands across the same close.
        let mut session = repeat_cast();
        sender(&mut session, SenderCommand::Seek { to: Duration::ZERO });
        player(&mut session, PlayerEvent::Closed { gen: Gen(1) });
        sender(&mut session, SenderCommand::Play);
        assert_eq!(loaded(&mut session, 2, 600), [PlayerCommand::Play]);
    }

    #[test]
    fn live_media_and_a_start_the_sender_named_are_left_alone() {
        for delivery in [Delivery::Live, Delivery::OnDemand { start_at_secs: Some(5.0) }] {
            let media = MediaDescriptor { delivery, ..film("http://192.0.2.10/a.mp4", "Example Film") };
            let mut session = cast(vec![point(None, 200)], media);
            assert!(!loaded(&mut session, 1, 600).contains(&PlayerCommand::Seek { to: secs(200) }));
            assert!(view(&session).get("resumedFromSecs").is_none());
        }
    }

    #[test]
    fn a_cast_waiting_for_play_continues_and_keeps_no_point_while_stopped() {
        let mut session = Session::new();
        session.set_resume_points(vec![point(None, 200)]);
        sender(&mut session, SenderCommand::SetUri(film("http://192.0.2.10/a.mp4", "Example Film")));
        assert_eq!(loaded(&mut session, 1, 600), [PlayerCommand::Seek { to: secs(200) }]);
        assert!(view(&session).get("stoppingPoint").is_none());
        sender(&mut session, SenderCommand::Play);
        sender(&mut session, SenderCommand::Pause);
        assert_eq!(view(&session)["stoppingPoint"]["positionSecs"], 200.0);
        sender(&mut session, SenderCommand::Stop);
        assert!(view(&session).get("stoppingPoint").is_none());
    }

    #[test]
    fn only_the_middle_of_a_video_is_unfinished() {
        let length = secs(600);
        assert_eq!(StoppingPoint::at(secs(29), length), None);
        assert_eq!(StoppingPoint::at(secs(30), length), Some(StoppingPoint::Unfinished { position: secs(30) }));
        assert_eq!(StoppingPoint::at(secs(204), length), Some(StoppingPoint::Unfinished { position: secs(200) }));
        assert_eq!(StoppingPoint::at(secs(570), length), Some(StoppingPoint::Finished));
        assert_eq!(StoppingPoint::at(secs(6840), secs(7200)), Some(StoppingPoint::Finished));
        assert_eq!(StoppingPoint::at(secs(40), secs(50)), Some(StoppingPoint::Finished));
    }
}
