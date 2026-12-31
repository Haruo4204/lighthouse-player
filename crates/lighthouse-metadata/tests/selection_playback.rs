//! Cross-module integration: selection -> playback -> recovery.
//!
//! Proves the chain the app must drive, using only public APIs:
//! `lighthouse-metadata` `recommend()` / `plan_fallback()` over fixture
//! `ResolvedStream`s, bridged through
//! `ResolvedStream::to_addon_stream()` +
//! `lighthouse_player::GatedStream::from_stream()` into
//! `lighthouse_player::Player<FakeEngine, _>`, with engine-confirmed
//! start, watchdog stall recovery, and bounded fallback that
//! preserves position and track preferences. A hand-picked stream
//! must not switch silently: its plan requires confirmation.
//!
//! Interface gaps this test had to bridge in test code (i.e. work
//! no production type does today; the app layer owns it):
//!
//! 1. There is no executor/orchestrator type. Nothing consumes a
//!    `FallbackPlan`, drives `Player::load` per attempt, or reacts
//!    to `PlayerState::Error` by advancing. The ~30 lines of glue
//!    below (gate -> load -> on error, next attempt) are the app's
//!    job; if the app forgets a step, no type error results.
//! 2. Preservation is two types with no conversion:
//!    `lighthouse_metadata::PlaybackPreservation` (position + language
//!    strings + subtitles-off) vs
//!    `lighthouse_player::PlaybackContinuity` (position +
//!    `TrackPreferences` + sync + volume/speed).
//!    `preservation_from` below is hand-written mapping; note the
//!    metadata type cannot represent forced-subtitle preference,
//!    sync offsets, volume, or speed, so plan-only preservation
//!    would lose them — the executor must also carry continuity.
//! 3. `FallbackPlan::preservation` is a snapshot from plan time.
//!    After a later attempt reaches a new position, the executor
//!    must refresh it (here via `StreamFallback::note_progress` +
//!    recomputing the resume point); the plan does not update.
//! 4. `requires_confirmation` is a bare flag. Nothing in either
//!    crate blocks a load when it is set; only executor discipline
//!    (asserted in the hand-picked test) honours it.
//! 5. `lighthouse_metadata::FALLBACK_BUDGET` (60 s wall clock) is a
//!    policy constant nothing enforces: `plan_fallback` bounds
//!    attempts, `StreamFallback` bounds attempts, and the player
//!    watchdog budget resets per load (`begin_load`). A global
//!    wall-clock bound across attempts is executor work.
//! 6. `recommend()` / `plan_fallback()` speak in indices into the
//!    caller's stream slice. There is no identity token, so the
//!    executor must keep that exact slice stable and un-reordered
//!    for the plan's lifetime.
//! 7. Gating a `ResolvedStream` re-derives an addon `Stream` via
//!    `to_addon_stream()` and re-classifies it. For a confirmed-
//!    local addon the caller must additionally thread
//!    `StreamResolution::confirmed_local_base_for` into
//!    `GatedStream::from_stream`; a lone `ResolvedStream` does not
//!    carry that base. (These fixtures are remote, so `None`.)
//!
//! What does compose cleanly: the attempt caps agree
//! (`lighthouse_metadata::MAX_FALLBACK_ATTEMPTS` ==
//! `lighthouse_player::MAX_FALLBACK_ATTEMPTS`, asserted below), the
//! gate accepts exactly the streams selection ranked, and
//! `Player::continuity` / `restore_continuity` round-trip
//! preferences across a fallback load.

use std::cell::RefCell;
use std::rc::Rc;

use lighthouse_metadata::{
    plan_fallback, recommend, PlaybackPreservation, ResolvedStream, ResolvedSubtitle, Seekability,
    SelectionOrigin, StreamPreferences, MAX_FALLBACK_ATTEMPTS as METADATA_MAX_ATTEMPTS,
};
use lighthouse_player::{
    EngineEvent, FakeCommand, FakeEngine, GatedStream, PlaybackContinuity, Player, PlayerState,
    ProgressUpdate, QueueItem, RecoveryAction, StreamFallback, SubtitlePreference,
    TrackPreferences, MAX_FALLBACK_ATTEMPTS as PLAYER_MAX_ATTEMPTS,
};
use url::Url;

type TestPlayer = Player<FakeEngine, Box<dyn FnMut(&ProgressUpdate)>>;

fn stream(addon: &str, host: &str, name: &str, resolution: u16) -> ResolvedStream {
    ResolvedStream {
        addon_id: addon.into(),
        addon_name: format!("Fixture {addon}"),
        also_from: Vec::new(),
        name: Some(name.into()),
        title: None,
        description: None,
        url: Url::parse(&format!(
            "https://{host}/{}.mkv",
            name.to_ascii_lowercase().replace([' ', '/'], "-")
        ))
        .unwrap(),
        resolution: Some(resolution),
        badges: Vec::new(),
        seekability: Seekability::Unknown,
        binge_group: None,
        filename: None,
        video_hash: None,
        video_size: None,
        not_web_ready: false,
        proxy_headers: None,
        embedded_subtitles: Vec::new(),
        rejected_embedded_subtitles: 0,
    }
}

/// Four candidates from four addons/hosts. With Arabic subtitles
/// preferred, index 1 (1080p + Arabic subs) is the auto-pick over
/// the bare 2160p at index 0 — the same scoring the selection unit
/// tests pin. Index 3 exists so the attempt bound has something
/// left to refuse.
fn fixtures() -> Vec<ResolvedStream> {
    let mut with_subs = stream("b", "cdn2.example.org", "Fixture 1080p WEB-DL", 1080);
    with_subs.embedded_subtitles = vec![ResolvedSubtitle {
        addon_id: "b".into(),
        addon_name: "Fixture b".into(),
        also_from: Vec::new(),
        id: "1".into(),
        lang: "ara".into(),
        label: Some("Arabic".into()),
        encoding: None,
        fps_milli: None,
        release_name: None,
        subtitle_file_name: None,
        url: Url::parse("https://subs.example.org/b-1.srt").unwrap(),
    }];
    vec![
        stream("a", "cdn1.example.org", "Fixture 2160p WEB-DL ENG", 2160),
        with_subs,
        stream("c", "cdn3.example.org", "Fixture 720p WEB-DL", 720),
        stream("d", "cdn4.example.org", "Fixture 480p HDTV", 480),
    ]
}

fn preferences() -> StreamPreferences {
    StreamPreferences {
        preferred_subtitle_languages: vec!["ar".into()],
        ..StreamPreferences::new()
    }
}

fn player() -> (TestPlayer, Rc<RefCell<Vec<ProgressUpdate>>>) {
    let updates = Rc::new(RefCell::new(Vec::new()));
    let sink_updates = Rc::clone(&updates);
    let sink: Box<dyn FnMut(&ProgressUpdate)> =
        Box::new(move |update| sink_updates.borrow_mut().push(update.clone()));
    (Player::new(FakeEngine::new(), sink), updates)
}

/// Executor glue (gap 1/7): gate the selected stream, then load.
/// Remote fixture, so no confirmed-local base.
fn load_attempt(player: &mut TestPlayer, stream: &ResolvedStream, resume_secs: f64) {
    let gated = GatedStream::from_stream(&stream.to_addon_stream(), None)
        .expect("selection-ranked fixture stream must pass the player gate");
    player
        .load(
            QueueItem::new("fixture-title", "Fixture Title"),
            &gated,
            resume_secs,
        )
        .expect("fake engine accepts the load");
}

/// Executor glue (gap 2): map player continuity onto the metadata
/// preservation shape. Forced-subtitle/sync/volume/speed have no
/// field on the metadata side and ride only in continuity.
fn preservation_from(continuity: &PlaybackContinuity) -> PlaybackPreservation {
    let (subtitle_language, subtitles_off) = match &continuity.preferences.subtitle {
        SubtitlePreference::Language(lang) => (Some(lang.clone()), false),
        SubtitlePreference::Off => (None, true),
        SubtitlePreference::Unset => (None, false),
    };
    PlaybackPreservation {
        position_secs: continuity.position_secs,
        audio_language: continuity.preferences.audio_language.clone(),
        subtitle_language,
        subtitles_off,
    }
}

/// (host, resume_secs) for every load the engine was asked to do.
fn loads(player: &TestPlayer) -> Vec<(Option<String>, f64)> {
    player
        .engine()
        .commands
        .iter()
        .filter_map(|command| match command {
            FakeCommand::Load {
                host, resume_secs, ..
            } => Some((host.clone(), *resume_secs)),
            _ => None,
        })
        .collect()
}

fn confirm_started(player: &mut TestPlayer, now_secs: f64) {
    player.engine_mut().push_event(EngineEvent::FileLoaded {
        duration_secs: 3600.0,
    });
    player.engine_mut().push_event(EngineEvent::PlaybackStarted);
    player.tick(now_secs);
    assert_eq!(player.state(), &PlayerState::Playing);
    assert!(player.snapshot().started);
}

#[test]
fn auto_pick_loads_and_playback_is_engine_confirmed() {
    let streams = fixtures();
    let pick = recommend(&streams, &preferences()).expect("an eligible stream exists");
    assert_eq!(pick.index, 1, "1080p + Arabic subs beats bare 2160p");
    assert!(pick.why.contains("Arabic subtitles"), "{}", pick.why);

    let (mut player, _updates) = player();
    load_attempt(&mut player, &streams[pick.index], 0.0);

    // Load accepted is not playback: Loading until the engine
    // confirms, and FileLoaded alone does not promote either.
    assert_eq!(player.state(), &PlayerState::Loading);
    assert!(!player.snapshot().started);
    assert_eq!(player.poll(), 0);
    assert_eq!(player.state(), &PlayerState::Loading);
    player.engine_mut().push_event(EngineEvent::FileLoaded {
        duration_secs: 3600.0,
    });
    player.tick(1.0);
    assert_eq!(player.state(), &PlayerState::Loading);
    assert!(!player.snapshot().started);

    player.engine_mut().push_event(EngineEvent::PlaybackStarted);
    player.tick(2.0);
    assert_eq!(player.state(), &PlayerState::Playing);
    assert!(player.snapshot().started);
    assert_eq!(
        loads(&player),
        vec![(Some("cdn2.example.org".to_owned()), 0.0)]
    );
}

#[test]
fn failure_and_stall_trigger_bounded_fallback_preserving_position_and_prefs() {
    // The two crates' attempt caps are one contract, not two.
    assert_eq!(METADATA_MAX_ATTEMPTS, PLAYER_MAX_ATTEMPTS as usize);

    let streams = fixtures();
    let prefs = preferences();
    let pick = recommend(&streams, &prefs).unwrap();
    assert_eq!(pick.index, 1);

    let (mut player, updates) = player();
    let track_prefs = TrackPreferences {
        audio_language: Some("eng".into()),
        subtitle: SubtitlePreference::Language("ara".into()),
        forced_subtitles: true,
        prefer_sdh: false,
    };
    player.set_preferences(track_prefs.clone());
    player.set_volume(40.0).unwrap();
    player.set_speed(1.25).unwrap();

    // Attempt 1: the auto-pick, playing, reaching 125 s.
    load_attempt(&mut player, &streams[pick.index], 0.0);
    confirm_started(&mut player, 1.0);
    player.engine_mut().push_event(EngineEvent::Position {
        position_secs: 125.0,
        duration_secs: 3600.0,
    });
    player.tick(2.0);

    // Simulated engine failure mid-playback.
    player
        .engine_mut()
        .push_event(EngineEvent::Error("connection reset".into()));
    player.tick(3.0);
    assert!(matches!(player.state(), &PlayerState::Error(_)));

    // Plan fallback at failure time, preserving where playback
    // actually reached (gap 3: preservation is a snapshot).
    let continuity = player.continuity();
    assert_eq!(continuity.position_secs, 125.0);
    let preservation = preservation_from(&continuity);
    assert_eq!(preservation.audio_language.as_deref(), Some("eng"));
    assert_eq!(preservation.subtitle_language.as_deref(), Some("ara"));
    assert!(!preservation.subtitles_off);
    assert_eq!(preservation.resume_position_secs(), 122.0);

    let plan = plan_fallback(
        &streams,
        pick.index,
        SelectionOrigin::Auto,
        &prefs,
        preservation,
    );
    assert!(!plan.requires_confirmation, "auto-pick may switch silently");
    assert_eq!(plan.attempts.len(), METADATA_MAX_ATTEMPTS);
    assert_eq!(plan.attempts[0].stream_index, pick.index);
    assert!(plan.next_after(METADATA_MAX_ATTEMPTS).is_none());
    for attempt in &plan.attempts[1..] {
        assert_ne!(attempt.addon_id, "b", "fallback prefers another addon");
        assert_ne!(attempt.host.as_deref(), Some("cdn2.example.org"));
        assert!(attempt.attribution.starts_with("via Fixture"));
        assert!(!attempt.attribution.contains("http"), "host only, no URL");
    }

    // Player-side bounded executor over the plan's indices. The
    // initial attempt is already spent.
    let mut fallback = StreamFallback::new(
        plan.attempts.iter().map(|a| a.stream_index).collect(),
        continuity,
    );
    assert_eq!(fallback.next_candidate(), Some(pick.index));

    // Attempt 2: next plan entry, resumed at 122 s (125 - 3 s
    // rewind), prefs/volume/speed restored from continuity.
    let attempt2 = fallback.next_candidate().expect("second attempt in budget");
    assert_eq!(attempt2, plan.attempts[1].stream_index);
    load_attempt(
        &mut player,
        &streams[attempt2],
        plan.preservation.resume_position_secs(),
    );
    player.restore_continuity(&fallback.continuity).unwrap();
    assert_eq!(player.preferences(), &track_prefs);
    assert_eq!(player.snapshot().volume, 40.0);
    assert_eq!(player.snapshot().speed, 1.25);
    confirm_started(&mut player, 4.0);
    player.engine_mut().push_event(EngineEvent::Position {
        position_secs: 200.0,
        duration_secs: 3600.0,
    });
    player.tick(5.0);

    // Stall: watchdog recovery fires first, on the same stream —
    // a reconnect seek to the last confirmed position, not an
    // immediate source switch.
    player
        .engine_mut()
        .push_event(EngineEvent::Buffering { percent: None });
    player.tick(6.0);
    assert_eq!(player.state(), &PlayerState::Buffering);
    let action = player.tick(22.0).expect("stall watchdog fires");
    assert!(
        matches!(
            action,
            RecoveryAction::ReconnectSeek {
                position_secs: 200.0,
                attempt: 1,
                ..
            }
        ),
        "{action:?}"
    );
    assert!(player
        .engine()
        .commands
        .contains(&FakeCommand::SeekTo(200.0)));
    assert_eq!(loads(&player).len(), 2, "watchdog did not switch source");

    // The reconnect fails too: engine error advances the plan.
    player
        .engine_mut()
        .push_event(EngineEvent::Error("connection reset".into()));
    player.tick(23.0);
    assert!(matches!(player.state(), &PlayerState::Error(_)));

    // Attempt 3 resumes from where attempt 2 reached (200 -> 197),
    // not from the plan-time snapshot (gap 3).
    fallback.note_progress(player.continuity().position_secs);
    let attempt3 = fallback.next_candidate().expect("third attempt in budget");
    assert_eq!(attempt3, plan.attempts[2].stream_index);
    let refreshed = PlaybackPreservation {
        position_secs: fallback.continuity.position_secs,
        ..plan.preservation.clone()
    };
    load_attempt(
        &mut player,
        &streams[attempt3],
        refreshed.resume_position_secs(),
    );
    player.restore_continuity(&fallback.continuity).unwrap();
    assert_eq!(player.preferences(), &track_prefs);
    confirm_started(&mut player, 24.0);

    // Attempt 3 fails as well: the budget is spent. No fourth
    // load happens even though a fourth fixture stream exists,
    // and total failure never marks the title watched/finished.
    player
        .engine_mut()
        .push_event(EngineEvent::Error("connection reset".into()));
    player.tick(25.0);
    assert!(matches!(player.state(), &PlayerState::Error(_)));
    assert_eq!(fallback.next_candidate(), None);
    assert_eq!(fallback.attempts_used(), PLAYER_MAX_ATTEMPTS);

    let loads = loads(&player);
    assert_eq!(loads.len(), METADATA_MAX_ATTEMPTS);
    assert_eq!(loads[0], (Some("cdn2.example.org".to_owned()), 0.0));
    assert_eq!(loads[1].1, 122.0);
    assert_eq!(loads[2].1, 197.0);
    assert!(
        loads
            .iter()
            .all(|(host, _)| host.as_deref() != Some("cdn4.example.org")),
        "the unplanned fourth stream was never loaded: {loads:?}"
    );
    assert!(
        updates.borrow().iter().all(|update| !update.finished),
        "fallback failure must not mark the title finished"
    );
}

#[test]
fn hand_picked_stream_requires_confirmation_before_switching() {
    let streams = fixtures();
    let prefs = preferences();
    // The user hand-picked the 720p stream, not the auto-pick.
    let hand_picked = 2;

    let (mut player, _updates) = player();
    load_attempt(&mut player, &streams[hand_picked], 0.0);
    confirm_started(&mut player, 1.0);
    player.engine_mut().push_event(EngineEvent::Position {
        position_secs: 60.0,
        duration_secs: 3600.0,
    });
    player.tick(2.0);
    player
        .engine_mut()
        .push_event(EngineEvent::Error("connection reset".into()));
    player.tick(3.0);
    assert!(matches!(player.state(), &PlayerState::Error(_)));

    let continuity = player.continuity();
    let plan = plan_fallback(
        &streams,
        hand_picked,
        SelectionOrigin::HandPicked,
        &prefs,
        preservation_from(&continuity),
    );
    assert!(plan.attempts.len() > 1, "a switch would occur");
    assert!(
        plan.requires_confirmation,
        "hand-picked stream must ask before switching"
    );
    // Contrast: the same stream auto-selected would not ask.
    let auto_plan = plan_fallback(
        &streams,
        hand_picked,
        SelectionOrigin::Auto,
        &prefs,
        preservation_from(&continuity),
    );
    assert!(!auto_plan.requires_confirmation);

    // Executor discipline (gap 4: the flag alone blocks nothing):
    // unconfirmed, no switch is loaded.
    let confirmed = false;
    if !plan.requires_confirmation || confirmed {
        let next = plan.next_after(1).unwrap();
        load_attempt(
            &mut player,
            &streams[next.stream_index],
            plan.preservation.resume_position_secs(),
        );
    }
    assert_eq!(loads(&player).len(), 1, "no silent switch from hand-pick");
    assert!(matches!(player.state(), &PlayerState::Error(_)));

    // After the user confirms, the next attempt loads at the
    // preserved position (60 -> 57) and plays.
    let next = plan.next_after(1).unwrap();
    load_attempt(
        &mut player,
        &streams[next.stream_index],
        plan.preservation.resume_position_secs(),
    );
    player.restore_continuity(&continuity).unwrap();
    confirm_started(&mut player, 4.0);
    let loads = loads(&player);
    assert_eq!(loads.len(), 2);
    assert_eq!(loads[1].0, next.host);
    assert_eq!(loads[1].1, 57.0);
}
