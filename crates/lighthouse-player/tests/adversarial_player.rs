//! Adversarial QA (Workstream G): interrupted/out-of-order playback
//! transitions, failed stream init, gate/header abuse. Former
//! `bug_*` tests now assert the fixed behaviour (Workstream D).

use std::collections::{HashMap, VecDeque};
use std::path::Path;

use lighthouse_addon::Stream;
use lighthouse_player::{
    mpv_options, sanitize_header_map, EngineError, EngineEvent, EpisodeQueue, FakeEngine,
    GatedStream, MpvEngine, PersistReason, Player, PlayerState, ProgressUpdate, QueueItem,
    UnavailableEngine,
};

fn gated() -> GatedStream {
    let stream: Stream =
        serde_json::from_str(r#"{"url":"https://cdn.example.org/movie.mkv"}"#).unwrap();
    GatedStream::from_stream(&stream, None).unwrap()
}

#[derive(Default)]
struct Sink(Vec<ProgressUpdate>);
impl lighthouse_player::ProgressSink for Sink {
    fn persist(&mut self, update: &ProgressUpdate) {
        self.0.push(update.clone());
    }
}

fn player() -> Player<FakeEngine, Sink> {
    Player::new(FakeEngine::new(), Sink::default())
}

fn playing(p: &mut Player<FakeEngine, Sink>) {
    p.load(QueueItem::new("tt1", "Movie"), &gated(), 100.0)
        .unwrap();
    p.engine_mut().push_event(EngineEvent::FileLoaded {
        duration_secs: 3600.0,
    });
    p.engine_mut().push_event(EngineEvent::PlaybackStarted);
    p.poll();
    assert_eq!(p.state(), &PlayerState::Playing);
}

#[test]
fn failed_stream_init_is_error_not_playing_and_persists_nothing() {
    let mut p = Player::new(UnavailableEngine::new("libmpv missing"), Sink::default());
    let err = p
        .load(QueueItem::new("tt1", "M"), &gated(), 0.0)
        .unwrap_err();
    assert!(matches!(err, lighthouse_player::PlayerError::Engine(_)));
    assert!(matches!(p.state(), PlayerState::Error(_)));
    assert!(p.sink().0.is_empty());
    // Stop from Error still leaves cleanly.
    p.stop().unwrap();
    assert_eq!(p.state(), &PlayerState::Idle);
}

#[test]
fn ended_during_loading_is_error_never_finished() {
    // EOF before PlaybackStarted is a dead source, whatever the
    // probed duration: it must enter Error (so stream fallback
    // advances) and must never persist a finished position for
    // a title that never played. At resume 0 nothing persists
    // at all (a zero write would clobber saved progress).
    for duration in [None, Some(3600.0)] {
        let mut p = player();
        p.load(QueueItem::new("tt1", "M"), &gated(), 0.0).unwrap();
        if let Some(duration_secs) = duration {
            p.engine_mut()
                .push_event(EngineEvent::FileLoaded { duration_secs });
        }
        p.engine_mut().push_event(EngineEvent::Ended);
        p.poll();
        assert!(
            matches!(p.state(), PlayerState::Error(_)),
            "duration {duration:?}: state {:?}",
            p.state()
        );
        assert!(
            p.sink().0.iter().all(|u| !u.finished),
            "duration {duration:?}: never-started stream persisted finished"
        );
        assert!(p.sink().0.is_empty(), "duration {duration:?}");
    }
    // Resuming mid-title: the resume point is preserved (Error
    // persist), not advanced to the end.
    let mut p = player();
    p.load(QueueItem::new("tt1", "M"), &gated(), 1200.0)
        .unwrap();
    p.engine_mut().push_event(EngineEvent::FileLoaded {
        duration_secs: 3600.0,
    });
    p.engine_mut().push_event(EngineEvent::Ended);
    p.poll();
    assert!(matches!(p.state(), PlayerState::Error(_)));
    let last = p.sink().0.last().unwrap();
    assert_eq!(last.reason, PersistReason::Error);
    assert_eq!(last.progress.position_secs, 1200.0);
    assert!(!last.finished);
}

#[test]
fn stale_events_after_stop_do_not_mutate_snapshot_or_state() {
    // Regression (fixed during this audit): after stop(), late
    // Position/FileLoaded/Seeked/Error events are ignored.
    let mut p = player();
    playing(&mut p);
    p.stop().unwrap();
    assert_eq!(p.snapshot().media_id, None);
    for event in [
        EngineEvent::Position {
            position_secs: 999.0,
            duration_secs: 3600.0,
        },
        EngineEvent::FileLoaded {
            duration_secs: 7200.0,
        },
        EngineEvent::Seeked {
            position_secs: 555.0,
        },
    ] {
        p.engine_mut().push_event(event);
    }
    p.poll();
    assert_eq!(p.snapshot().position_secs, 0.0);
    assert_eq!(p.snapshot().duration_secs, 0.0);
    p.engine_mut()
        .push_event(EngineEvent::Error("late failure".into()));
    p.poll();
    assert_eq!(p.state(), &PlayerState::Idle);
    assert_eq!(p.snapshot().media_id, None);
}

#[test]
fn regression_shutdown_event_keeps_media_and_position() {
    // BUG (low, streaming/player): EngineEvent::Shutdown goes Idle but
    // retains media_id/position/duration, unlike stop(). A later load
    // then skips the EpisodeSwitch persist (state not active).
    let mut p = player();
    playing(&mut p);
    p.engine_mut().push_event(EngineEvent::Shutdown);
    p.poll();
    assert_eq!(p.state(), &PlayerState::Idle);
    assert_eq!(p.snapshot().media_id, None);
    assert_eq!(p.snapshot().position_secs, 0.0);
}

#[test]
fn regression_pause_during_loading_then_start_sticks_paused() {
    // BUG (medium, streaming/player): a Paused event during Loading
    // moves to Paused (started=false, progress persisted). When the
    // engine then reports PlaybackStarted it is ignored outside
    // Loading/Buffering, so UI says Paused while audio plays.
    let mut p = player();
    p.load(QueueItem::new("tt1", "M"), &gated(), 10.0).unwrap();
    p.engine_mut().push_event(EngineEvent::Paused);
    p.poll();
    assert_eq!(p.state(), &PlayerState::Loading);
    assert!(!p.snapshot().started);
    p.engine_mut().push_event(EngineEvent::PlaybackStarted);
    p.poll();
    assert!(p.snapshot().started, "start event honoured");
    p.engine_mut().push_event(EngineEvent::Paused);
    p.poll();
    assert_eq!(p.state(), &PlayerState::Paused);
}

#[test]
fn regression_load_with_queue_mutates_queue_before_validation() {
    // BUG (low, streaming/player): load_with_queue installs the new
    // queue before resume validation / engine load, so a rejected load
    // leaves queue pointing at an episode that is not loaded.
    let mut p = player();
    playing(&mut p);
    let queue = EpisodeQueue::new(
        vec![QueueItem::new("e1", "E1"), QueueItem::new("e2", "E2")],
        1,
    );
    assert!(p.load_with_queue(queue, &gated(), f64::NAN).is_err());
    assert!(
        p.queue().current().is_none(),
        "queue unchanged on rejected load"
    );
    assert_eq!(
        p.snapshot().media_id.as_deref(),
        Some("tt1"),
        "still old media"
    );
    assert_eq!(p.state(), &PlayerState::Playing);
}

#[test]
fn regression_next_episode_persists_repeatedly_and_advances_without_load() {
    // BUG (low, streaming/player): next_episode() persists + advances
    // immediately; calling it again (double-click / caller then fails
    // to resolve a stream) persists again and skips another episode,
    // while media_id still names the old episode.
    let mut p = player();
    let queue = EpisodeQueue::new(
        vec![
            QueueItem::new("e1", "E1"),
            QueueItem::new("e2", "E2"),
            QueueItem::new("e3", "E3"),
        ],
        0,
    );
    p.load_with_queue(queue, &gated(), 0.0).unwrap();
    p.engine_mut().push_event(EngineEvent::PlaybackStarted);
    p.poll();
    assert_eq!(p.next_episode().unwrap().id, "e2");
    assert_eq!(
        p.next_episode().unwrap().id,
        "e2",
        "idempotent until loaded"
    );
    assert_eq!(p.snapshot().media_id.as_deref(), Some("e1"));
    let switches = p
        .sink()
        .0
        .iter()
        .filter(|u| u.reason == PersistReason::EpisodeSwitch)
        .count();
    assert_eq!(switches, 1);
}

/// Engine whose stop() fails once, to probe partial-failure handling.
struct FlakyEngine {
    events: VecDeque<EngineEvent>,
    fail_stop: bool,
    fail_unmute: bool,
    volume: f64,
    muted: bool,
}
impl MpvEngine for FlakyEngine {
    fn load(&mut self, _s: &GatedStream, _r: f64) -> Result<(), EngineError> {
        Ok(())
    }
    fn pause(&mut self) -> Result<(), EngineError> {
        Ok(())
    }
    fn resume(&mut self) -> Result<(), EngineError> {
        Ok(())
    }
    fn seek_to(&mut self, _p: f64) -> Result<(), EngineError> {
        Ok(())
    }
    fn set_volume(&mut self, v: f64) -> Result<(), EngineError> {
        self.volume = v;
        Ok(())
    }
    fn set_muted(&mut self, m: bool) -> Result<(), EngineError> {
        if self.fail_unmute && !m {
            return Err(EngineError::CommandFailed("unmute failed".into()));
        }
        self.muted = m;
        Ok(())
    }
    fn set_speed(&mut self, _s: f64) -> Result<(), EngineError> {
        Ok(())
    }
    fn add_subtitle_file(&mut self, _p: &Path) -> Result<(), EngineError> {
        Ok(())
    }
    fn stop(&mut self) -> Result<(), EngineError> {
        if self.fail_stop {
            self.fail_stop = false;
            return Err(EngineError::CommandFailed("stop failed".into()));
        }
        Ok(())
    }
    fn shutdown(&mut self) -> Result<(), EngineError> {
        Ok(())
    }
    fn poll_event(&mut self) -> Option<EngineEvent> {
        self.events.pop_front()
    }
}

#[test]
fn regression_failed_stop_persists_again_on_retry() {
    // BUG (low, streaming/player): stop() persists before engine.stop();
    // on engine failure state stays Playing, so the retry persists a
    // second identical Stop update.
    let engine = FlakyEngine {
        events: VecDeque::new(),
        fail_stop: true,
        fail_unmute: false,
        volume: 100.0,
        muted: false,
    };
    let mut p = Player::new(engine, Sink::default());
    p.load(QueueItem::new("tt1", "M"), &gated(), 0.0).unwrap();
    p.engine_mut()
        .events
        .push_back(EngineEvent::PlaybackStarted);
    p.poll();
    assert!(p.stop().is_err());
    assert_eq!(p.state(), &PlayerState::Playing);
    p.stop().unwrap();
    let stops = p
        .sink()
        .0
        .iter()
        .filter(|u| u.reason == PersistReason::Stop)
        .count();
    assert_eq!(stops, 1, "no duplicate Stop persist");
}

#[test]
fn absurd_control_values() {
    let mut p = player();
    playing(&mut p);
    assert!(p.seek_to(f64::NAN).is_err());
    assert!(p.seek_by(f64::INFINITY).is_err());
    assert_eq!(p.seek_to(1e308).unwrap(), 3600.0, "seek clamps to duration");
    assert_eq!(p.seek_to(-50.0).unwrap(), 0.0);
    assert!(p.set_volume(f64::NAN).is_err());
    assert_eq!(p.set_volume(1e308).unwrap(), 100.0);
    assert!(p.set_speed(0.0).is_err());
    assert!(p.set_speed(100.0).is_err());
    assert!(p.load(QueueItem::new("x", "X"), &gated(), -1.0).is_err());
    assert!(p
        .load(QueueItem::new("x", "X"), &gated(), f64::INFINITY)
        .is_err());
}

#[test]
fn out_of_order_event_storm_never_panics() {
    let mut p = player();
    playing(&mut p);
    for event in [
        EngineEvent::Buffering {
            percent: Some(f64::NAN),
        },
        EngineEvent::Buffering {
            percent: Some(1e308),
        },
        EngineEvent::Resumed,
        EngineEvent::Paused,
        EngineEvent::BufferingEnded,
        EngineEvent::Position {
            position_secs: f64::NAN,
            duration_secs: -1.0,
        },
        EngineEvent::Position {
            position_secs: 1e308,
            duration_secs: 3600.0,
        },
        EngineEvent::Seeked {
            position_secs: f64::INFINITY,
        },
        EngineEvent::Ended,
        EngineEvent::Ended,
        EngineEvent::PlaybackStarted,
        EngineEvent::Paused,
    ] {
        p.engine_mut().push_event(event);
    }
    p.poll();
    assert_eq!(p.state(), &PlayerState::Ended);
    assert!(p.snapshot().position_secs <= 3600.0);
}

#[test]
fn regression_whitespace_only_header_value_survives_as_empty() {
    // BUG (low, streaming/player): "   " passes the printable-ASCII
    // check, then trim() stores an empty User-Agent that is rendered
    // into mpv http-header-fields as `User-Agent: `.
    let mut map = HashMap::new();
    map.insert("User-Agent".to_owned(), "   ".to_owned());
    map.insert("Authorization".to_owned(), "Bearer secret".to_owned());
    map.insert("Cookie".to_owned(), "session=secret".to_owned());
    map.insert("X-Api-Key".to_owned(), "secret".to_owned());
    let out = sanitize_header_map(&map);
    assert!(out.headers().is_empty());
    assert_eq!(out.mpv_http_header_fields(), None);
    assert_eq!(out.dropped().len(), 4);
}

#[test]
fn header_injection_and_huge_maps() {
    let mut map = HashMap::new();
    map.insert("Accept".to_owned(), "text/html\r\nX-Evil: 1".to_owned());
    map.insert("Accept-Language".to_owned(), "ar-EG,ar;q=0.9".to_owned());
    map.insert("User-Agent".to_owned(), "x".repeat(10_000));
    for i in 0..5_000 {
        map.insert(format!("X-Junk-{i}"), "v".repeat(100));
    }
    let out = sanitize_header_map(&map);
    assert_eq!(out.headers().len(), 1, "only Accept-Language survives");
    assert_eq!(out.headers()[0].0, "Accept-Language");
    // BUG(low): dropped retains all 5k attacker-chosen names unbounded.
    assert_eq!(
        out.dropped().len(),
        lighthouse_player::MAX_DROPPED_HEADER_NAMES
    );
    // Comma in a kept value is escaped for mpv list syntax.
    assert!(out.mpv_http_header_fields().unwrap().contains("\\,"));
}

#[test]
fn regression_gated_stream_keeps_unbounded_duplicate_subtitles() {
    // BUG (low, streaming/player): gate has no subtitle count cap or
    // dedup (the metadata resolver dedups, the gate does not).
    let subs: Vec<String> = (0..5_000)
        .map(|i| format!(r#"{{"id":"{i}","url":"https://cdn.example.org/ar.srt","lang":"ara"}}"#))
        .collect();
    let stream: Stream = serde_json::from_str(&format!(
        r#"{{"url":"https://cdn.example.org/m.mkv","subtitles":[{}]}}"#,
        subs.join(",")
    ))
    .unwrap();
    let gated = GatedStream::from_stream(&stream, None).unwrap();
    assert_eq!(
        gated.subtitles().len(),
        lighthouse_player::MAX_GATED_SUBTITLES
    );
    assert!(gated.rejected_subtitles() > 0);
}

#[test]
fn mpv_options_absurd_wid_accepted() {
    // wid is caller-supplied (app), but pin that no validation exists.
    for wid in [0, -1, i64::MIN, i64::MAX] {
        let opts = mpv_options(Some(wid));
        assert!(opts
            .iter()
            .any(|(k, v)| k == "wid" && v == &wid.to_string()));
    }
    assert!(!mpv_options(None).iter().any(|(k, _)| k == "wid"));
}

#[test]
fn queue_edges() {
    let mut q = EpisodeQueue::new(vec![], 5);
    assert!(q.current().is_none() && q.advance().is_none() && q.retreat().is_none());
    let mut q = EpisodeQueue::new(vec![QueueItem::new("e1", "E1")], usize::MAX);
    assert_eq!(q.index(), Some(0), "start index clamped");
    assert!(q.advance().is_none());
    assert_eq!(q.index(), Some(0));
}
