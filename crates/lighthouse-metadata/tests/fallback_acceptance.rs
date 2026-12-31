//! Team 26 playback-fallback acceptance (headless, honest).
//!
//! Executor path under test: `FallbackOrchestrator`
//! (lighthouse-metadata) driving the real `Player` state machine
//! (lighthouse-player) through the `PlaybackDriver` adapter shape the
//! app implements — gate inside `load`, preservation read from
//! player continuity, continuity preferences re-applied from the
//! preservation argument inside `restore`.
//!
//! **FakeEngine is a mock.** It records commands and replays
//! queued events; it never decodes, buffers from a network, or
//! renders. Nothing here is real libmpv verification — that
//! remains a Windows-session check with the actual DLL.
//!
//! Coverage beyond `orchestrator_playback.rs` /
//! `selection_playback.rs`: distinct next sources with the
//! terminal `Exhausted` outcome asserted, audio + subtitle
//! preservation re-resolving against a *new file's* track ids,
//! subtitles-off preservation, hand-picked decline, consent
//! covering later failures of the same title, stall-watchdog
//! recovery on the same source (no fallback attempt consumed),
//! stall-watchdog give-up advancing to the next source, and
//! exhaustion writing no watch history / progress in a real
//! (in-memory) database.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use lighthouse_core::{MediaId, MediaItem, MediaKind, Profile, WatchProgress};
use lighthouse_db::Database;
use lighthouse_metadata::{
    DriverState, FallbackOrchestrator, MetadataService, MetadataServiceConfig, OrchestratorOutcome,
    PlaybackDriver, PlaybackPreservation, PlaybackSession, ResolvedStream, Seekability,
    SelectionOrigin, StreamPreferences, MAX_FALLBACK_ATTEMPTS,
};
use lighthouse_player::{
    EngineEvent, FakeCommand, FakeEngine, GatedStream, Player, PlayerState, ProgressUpdate,
    QueueItem, SubtitlePreference, TrackInfo, TrackKind, TrackPreferences,
};
use url::Url;

type TestPlayer = Player<FakeEngine, Box<dyn FnMut(&ProgressUpdate)>>;

/// App-shaped adapter. Unlike the earlier cross-module test,
/// `restore` applies the preservation it is *handed* (audio
/// language, subtitle language / off) rather than re-reading
/// player continuity, so a preservation value that failed to
/// travel through the orchestrator would fail these tests.
struct PlayerDriver {
    player: TestPlayer,
    restored: Vec<PlaybackPreservation>,
}

impl PlaybackDriver for PlayerDriver {
    fn load(&mut self, stream: &ResolvedStream, resume_secs: f64) -> Result<(), String> {
        let gated = GatedStream::from_stream(&stream.to_addon_stream(), None)
            .map_err(|error| error.to_string())?;
        self.player
            .load(
                QueueItem::new("fixture-title", "Fixture Title"),
                &gated,
                resume_secs,
            )
            .map_err(|error| error.to_string())
    }
    fn tick(&mut self, now_secs: f64) {
        self.player.tick(now_secs);
    }
    fn state(&self) -> DriverState {
        match self.player.state() {
            PlayerState::Idle => DriverState::Idle,
            PlayerState::Loading => DriverState::Loading,
            PlayerState::Buffering => DriverState::Buffering,
            PlayerState::Playing => DriverState::Playing,
            PlayerState::Paused => DriverState::Paused,
            PlayerState::Ended => DriverState::Ended,
            PlayerState::Error(error) => DriverState::Error(error.clone()),
        }
    }
    fn preservation(&self) -> PlaybackPreservation {
        let continuity = self.player.continuity();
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
    fn restore(&mut self, preservation: &PlaybackPreservation) {
        self.restored.push(preservation.clone());
        let mut preferences = self.player.preferences().clone();
        preferences.audio_language = preservation.audio_language.clone();
        preferences.subtitle = if preservation.subtitles_off {
            SubtitlePreference::Off
        } else if let Some(lang) = &preservation.subtitle_language {
            SubtitlePreference::Language(lang.clone())
        } else {
            SubtitlePreference::Unset
        };
        self.player.set_preferences(preferences);
    }
}

fn stream(addon: &str, host: &str, resolution: u16) -> ResolvedStream {
    ResolvedStream {
        addon_id: addon.into(),
        addon_name: format!("Fixture {addon}"),
        also_from: Vec::new(),
        name: Some(format!("Fixture {resolution}p WEB-DL")),
        title: None,
        description: None,
        url: Url::parse(&format!("https://{host}/{addon}.mkv")).unwrap(),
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

/// Five candidates, five addons/hosts: the bound must refuse
/// two of them, not merely run out of fixtures.
fn fixtures() -> Vec<ResolvedStream> {
    vec![
        stream("a", "cdn1.example.org", 1080),
        stream("b", "cdn2.example.org", 1080),
        stream("c", "cdn3.example.org", 720),
        stream("d", "cdn4.example.org", 480),
        stream("e", "cdn5.example.org", 360),
    ]
}

fn preservation(position_secs: f64) -> PlaybackPreservation {
    PlaybackPreservation {
        position_secs,
        audio_language: Some("eng".into()),
        subtitle_language: Some("ara".into()),
        subtitles_off: false,
    }
}

fn driver() -> (PlayerDriver, Rc<RefCell<Vec<ProgressUpdate>>>) {
    let updates = Rc::new(RefCell::new(Vec::new()));
    let sink_updates = Rc::clone(&updates);
    let sink: Box<dyn FnMut(&ProgressUpdate)> =
        Box::new(move |update| sink_updates.borrow_mut().push(update.clone()));
    (
        PlayerDriver {
            player: Player::new(FakeEngine::new(), sink),
            restored: Vec::new(),
        },
        updates,
    )
}

fn loads(driver: &PlayerDriver) -> Vec<(Option<String>, f64)> {
    driver
        .player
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

fn seek_count(driver: &PlayerDriver, target: f64) -> usize {
    driver
        .player
        .engine()
        .commands
        .iter()
        .filter(|command| **command == FakeCommand::SeekTo(target))
        .count()
}

fn confirm_started(driver: &mut PlayerDriver) {
    driver
        .player
        .engine_mut()
        .push_event(EngineEvent::FileLoaded {
            duration_secs: 3600.0,
        });
    driver
        .player
        .engine_mut()
        .push_event(EngineEvent::PlaybackStarted);
}

fn report_position(driver: &mut PlayerDriver, position_secs: f64) {
    driver
        .player
        .engine_mut()
        .push_event(EngineEvent::Position {
            position_secs,
            duration_secs: 3600.0,
        });
}

fn fail(driver: &mut PlayerDriver) {
    driver
        .player
        .engine_mut()
        .push_event(EngineEvent::Error("connection reset".into()));
}

fn track(id: i64, kind: TrackKind, lang: &str, selected: bool) -> TrackInfo {
    let mut track = TrackInfo::new(id, kind, "aac").with_lang(Some(lang));
    track.selected = selected;
    track
}

/// Start an auto-selected orchestrator, engine-confirm playback,
/// and report `position_secs`. Player preferences deliberately
/// start as jpn/off so preservation restore is observable.
fn start_playing(
    origin: SelectionOrigin,
    initial_index: usize,
    preserved: PlaybackPreservation,
    position_secs: f64,
) -> (
    FallbackOrchestrator,
    PlayerDriver,
    Rc<RefCell<Vec<ProgressUpdate>>>,
) {
    let mut orch = FallbackOrchestrator::new(
        fixtures(),
        initial_index,
        origin,
        &StreamPreferences::new(),
        preserved,
        0.0,
    );
    let (mut driver, updates) = driver();
    driver.player.set_preferences(TrackPreferences {
        audio_language: Some("jpn".into()),
        subtitle: SubtitlePreference::Off,
        forced_subtitles: false,
        prefer_sdh: false,
    });
    assert!(matches!(
        orch.start(&mut driver, 0.0),
        OrchestratorOutcome::Loaded { attempt: 0, .. }
    ));
    confirm_started(&mut driver);
    assert!(matches!(
        orch.tick(&mut driver, 1.0),
        OrchestratorOutcome::Playing { attempt: 0, .. }
    ));
    report_position(&mut driver, position_secs);
    orch.tick(&mut driver, 2.0);
    (orch, driver, updates)
}

#[test]
fn auto_failure_advances_to_next_sources_bounded_at_three_and_exhausts() {
    let (mut orch, mut driver, updates) =
        start_playing(SelectionOrigin::Auto, 0, preservation(0.0), 125.0);

    // Preservation travelled: eng/ara replaced the player's
    // jpn/off, and re-resolve against this file's track ids
    // (engine default jpn audio / eng subtitle selected).
    assert_eq!(driver.restored.len(), 1);
    assert_eq!(
        driver.player.preferences().audio_language.as_deref(),
        Some("eng")
    );
    assert_eq!(
        driver.player.preferences().subtitle,
        SubtitlePreference::Language("ara".into())
    );
    driver.player.engine_mut().set_track_list(vec![
        track(1, TrackKind::Audio, "jpn", true),
        track(2, TrackKind::Audio, "eng", false),
        track(3, TrackKind::Subtitle, "eng", true),
        track(4, TrackKind::Subtitle, "ara", false),
    ]);
    orch.tick(&mut driver, 2.5);
    assert_eq!(driver.player.selection().audio, Some(2));
    assert_eq!(driver.player.selection().subtitle, Some(4));

    // Failure 1 -> next source, 125 - 3 s rewind, prefs intact.
    fail(&mut driver);
    assert!(matches!(
        orch.tick(&mut driver, 3.0),
        OrchestratorOutcome::Loaded { attempt: 1, .. }
    ));
    let after_first = loads(&driver);
    assert_eq!(after_first.len(), 2);
    assert_ne!(
        after_first[1].0, after_first[0].0,
        "next source, not a reload"
    );
    assert_eq!(after_first[1].1, 122.0);
    assert_eq!(driver.restored.len(), 2);
    assert_eq!(driver.restored[1].position_secs, 125.0);
    assert_eq!(driver.restored[1].audio_language.as_deref(), Some("eng"));
    assert_eq!(driver.restored[1].subtitle_language.as_deref(), Some("ara"));

    // New file, new track ids: preferences re-resolve, ids from
    // the old file are not carried over.
    confirm_started(&mut driver);
    assert!(matches!(
        orch.tick(&mut driver, 4.0),
        OrchestratorOutcome::Playing { attempt: 1, .. }
    ));
    driver.player.engine_mut().set_track_list(vec![
        track(7, TrackKind::Audio, "eng", false),
        track(8, TrackKind::Audio, "jpn", true),
        track(9, TrackKind::Subtitle, "ara", false),
        track(10, TrackKind::Subtitle, "eng", true),
    ]);
    orch.tick(&mut driver, 4.5);
    assert_eq!(driver.player.selection().audio, Some(7));
    assert_eq!(driver.player.selection().subtitle, Some(9));

    // Failure 2 at a later position -> third source at 197.
    report_position(&mut driver, 200.0);
    orch.tick(&mut driver, 5.0);
    fail(&mut driver);
    assert!(matches!(
        orch.tick(&mut driver, 6.0),
        OrchestratorOutcome::Loaded { attempt: 2, .. }
    ));
    assert_eq!(loads(&driver)[2].1, 197.0);

    // Failure 3 -> terminal Exhausted. Exactly three distinct
    // sources loaded; the remaining fixtures never were.
    confirm_started(&mut driver);
    orch.tick(&mut driver, 7.0);
    fail(&mut driver);
    let exhausted = orch.tick(&mut driver, 8.0);
    assert_eq!(
        exhausted,
        OrchestratorOutcome::Exhausted {
            attempts_used: MAX_FALLBACK_ATTEMPTS,
            last_error: "The connection was lost. Check your internet, then try again.".into(),
        }
    );
    let all = loads(&driver);
    assert_eq!(all.len(), MAX_FALLBACK_ATTEMPTS);
    let mut hosts: Vec<_> = all.iter().map(|(host, _)| host.clone()).collect();
    hosts.sort();
    hosts.dedup();
    assert_eq!(hosts.len(), 3, "three distinct sources: {all:?}");
    assert_eq!(orch.attempts_used(), MAX_FALLBACK_ATTEMPTS);

    // Terminal is sticky across every entry point; no 4th load.
    assert_eq!(orch.tick(&mut driver, 9.0), exhausted);
    assert_eq!(orch.start(&mut driver, 9.0), exhausted);
    assert_eq!(orch.confirm_switch(&mut driver, 9.0), exhausted);
    assert_eq!(orch.decline_switch(), exhausted);
    assert_eq!(loads(&driver).len(), MAX_FALLBACK_ATTEMPTS);
    assert!(updates.borrow().iter().all(|update| !update.finished));
}

#[test]
fn subtitles_off_and_audio_language_survive_fallback() {
    let preserved = PlaybackPreservation {
        position_secs: 0.0,
        audio_language: Some("spa".into()),
        subtitle_language: None,
        subtitles_off: true,
    };
    let (mut orch, mut driver, _updates) = start_playing(SelectionOrigin::Auto, 0, preserved, 90.0);
    assert_eq!(
        driver.player.preferences().audio_language.as_deref(),
        Some("spa")
    );
    assert_eq!(
        driver.player.preferences().subtitle,
        SubtitlePreference::Off
    );

    // A selected subtitle in the file is deselected, not kept.
    driver.player.engine_mut().set_track_list(vec![
        track(1, TrackKind::Audio, "spa", false),
        track(2, TrackKind::Subtitle, "eng", true),
    ]);
    orch.tick(&mut driver, 2.5);
    assert_eq!(driver.player.selection().audio, Some(1));
    assert_eq!(driver.player.selection().subtitle, None);

    fail(&mut driver);
    assert!(matches!(
        orch.tick(&mut driver, 3.0),
        OrchestratorOutcome::Loaded { attempt: 1, .. }
    ));
    assert_eq!(loads(&driver)[1].1, 87.0);
    assert!(driver.restored[1].subtitles_off);
    assert_eq!(
        driver.player.preferences().audio_language.as_deref(),
        Some("spa")
    );
    assert_eq!(
        driver.player.preferences().subtitle,
        SubtitlePreference::Off
    );
}

#[test]
fn hand_picked_decline_is_terminal_and_loads_nothing_more() {
    let (mut orch, mut driver, _updates) =
        start_playing(SelectionOrigin::HandPicked, 2, preservation(60.0), 60.0);
    assert_eq!(loads(&driver)[0].1, 60.0, "first attempt exact resume");

    fail(&mut driver);
    let awaiting = orch.tick(&mut driver, 3.0);
    assert!(matches!(
        awaiting,
        OrchestratorOutcome::AwaitingConfirmation { .. }
    ));
    // Ticking / re-starting while awaiting neither loads nor
    // answers the question.
    assert_eq!(orch.tick(&mut driver, 4.0), awaiting);
    assert_eq!(orch.start(&mut driver, 4.0), awaiting);
    assert_eq!(loads(&driver).len(), 1, "no silent switch");

    let declined = orch.decline_switch();
    assert_eq!(
        declined,
        OrchestratorOutcome::Exhausted {
            attempts_used: 1,
            last_error: "switch declined".into(),
        }
    );
    assert_eq!(orch.confirm_switch(&mut driver, 5.0), declined);
    assert_eq!(orch.tick(&mut driver, 5.0), declined);
    assert_eq!(loads(&driver).len(), 1);
    assert_eq!(orch.attempts_used(), 1);
}

#[test]
fn hand_picked_confirm_preserves_state_and_covers_later_failures() {
    let (mut orch, mut driver, _updates) =
        start_playing(SelectionOrigin::HandPicked, 2, preservation(60.0), 125.0);
    let hand_picked_host = loads(&driver)[0].0.clone();

    fail(&mut driver);
    assert!(matches!(
        orch.tick(&mut driver, 3.0),
        OrchestratorOutcome::AwaitingConfirmation { .. }
    ));
    assert_eq!(loads(&driver).len(), 1);

    // Slow consent: think-time is paused out of the fallback
    // budget, so confirming far later still switches, at the
    // preserved position with preserved languages.
    assert!(matches!(
        orch.confirm_switch(&mut driver, 10_000.0),
        OrchestratorOutcome::Loaded { attempt: 1, .. }
    ));
    let after_confirm = loads(&driver);
    assert_eq!(after_confirm.len(), 2);
    assert_ne!(after_confirm[1].0, hand_picked_host);
    assert_eq!(after_confirm[1].1, 122.0);
    assert_eq!(
        driver.player.preferences().audio_language.as_deref(),
        Some("eng")
    );
    assert_eq!(
        driver.player.preferences().subtitle,
        SubtitlePreference::Language("ara".into())
    );

    // Consent is per-title: the next failure advances without
    // asking again, still inside the 3-attempt bound.
    confirm_started(&mut driver);
    orch.tick(&mut driver, 10_001.0);
    report_position(&mut driver, 200.0);
    orch.tick(&mut driver, 10_002.0);
    fail(&mut driver);
    assert!(matches!(
        orch.tick(&mut driver, 10_003.0),
        OrchestratorOutcome::Loaded { attempt: 2, .. }
    ));
    assert_eq!(loads(&driver).len(), 3);
    assert_eq!(loads(&driver)[2].1, 197.0);
}

#[test]
fn stall_watchdog_recovers_same_source_without_consuming_fallback() {
    let (mut orch, mut driver, _updates) =
        start_playing(SelectionOrigin::Auto, 0, preservation(0.0), 200.0);

    driver
        .player
        .engine_mut()
        .push_event(EngineEvent::Buffering { percent: None });
    assert_eq!(
        orch.tick(&mut driver, 10.0),
        OrchestratorOutcome::InProgress { attempt: 0 }
    );
    assert_eq!(driver.player.state(), &PlayerState::Buffering);

    // Sub-threshold stall: no reconnect seek, no source switch.
    assert_eq!(
        orch.tick(&mut driver, 24.0),
        OrchestratorOutcome::InProgress { attempt: 0 }
    );
    assert_eq!(seek_count(&driver, 200.0), 0);
    assert_eq!(loads(&driver).len(), 1);

    // Past the 15 s stall threshold: reconnect seek to the last
    // confirmed position on the *same* source. The orchestrator
    // neither loads a fallback nor consumes an attempt.
    assert_eq!(
        orch.tick(&mut driver, 26.0),
        OrchestratorOutcome::InProgress { attempt: 0 }
    );
    assert_eq!(seek_count(&driver, 200.0), 1);
    assert_eq!(loads(&driver).len(), 1);
    assert_eq!(orch.attempts_used(), 1);

    // The reconnect works: playback resumes and advances on
    // attempt 0.
    driver
        .player
        .engine_mut()
        .push_event(EngineEvent::PlaybackStarted);
    report_position(&mut driver, 205.0);
    assert!(matches!(
        orch.tick(&mut driver, 27.0),
        OrchestratorOutcome::Playing { attempt: 0, .. }
    ));
    assert_eq!(loads(&driver).len(), 1);
    assert_eq!(orch.attempts_used(), 1);
}

#[test]
fn stall_watchdog_give_up_advances_to_next_source_preserving_state() {
    let (mut orch, mut driver, updates) =
        start_playing(SelectionOrigin::Auto, 0, preservation(0.0), 300.0);
    let first_host = loads(&driver)[0].0.clone();

    driver
        .player
        .engine_mut()
        .push_event(EngineEvent::Buffering { percent: None });
    orch.tick(&mut driver, 10.0);

    // Three bounded reconnect seeks (15 s stall window each),
    // still on the same source, still attempt 0.
    for now in [26.0, 42.0, 58.0] {
        assert_eq!(
            orch.tick(&mut driver, now),
            OrchestratorOutcome::InProgress { attempt: 0 },
            "t={now}"
        );
        assert_eq!(loads(&driver).len(), 1, "t={now}");
    }
    assert_eq!(seek_count(&driver, 300.0), 3);

    // Watchdog budget spent: player enters Error, orchestrator
    // advances to the next source at 300 - 3 s, prefs preserved.
    assert!(matches!(
        orch.tick(&mut driver, 74.0),
        OrchestratorOutcome::Loaded { attempt: 1, .. }
    ));
    let after = loads(&driver);
    assert_eq!(after.len(), 2);
    assert_ne!(after[1].0, first_host);
    assert_eq!(after[1].1, 297.0);
    assert_eq!(driver.restored.last().unwrap().position_secs, 300.0);
    assert_eq!(
        driver.player.preferences().audio_language.as_deref(),
        Some("eng")
    );
    assert_eq!(
        driver.player.preferences().subtitle,
        SubtitlePreference::Language("ara".into())
    );
    assert!(updates.borrow().iter().all(|update| !update.finished));

    // And the fallback source actually plays.
    confirm_started(&mut driver);
    assert!(matches!(
        orch.tick(&mut driver, 75.0),
        OrchestratorOutcome::Playing { attempt: 1, .. }
    ));
}

#[test]
fn exhaustion_never_marks_watched_and_checkpoint_is_the_only_write() {
    // Real database (in-memory): exhaustion must write neither
    // watch history nor playback progress.
    let db = Arc::new(Mutex::new(Database::open_in_memory().unwrap()));
    let service =
        MetadataService::with_shared_db(db.clone(), MetadataServiceConfig::default()).unwrap();
    let profile = Profile::new("Fixture");
    let media_id = MediaId::imdb("tt0000026").unwrap();
    {
        let db = db.lock().unwrap();
        db.create_profile(&profile, 1).unwrap();
        db.upsert_media_item(
            &MediaItem::new(media_id.clone(), MediaKind::Movie, "Fixture Title"),
            1,
        )
        .unwrap();
    }

    let orch = FallbackOrchestrator::new(
        fixtures(),
        0,
        SelectionOrigin::Auto,
        &StreamPreferences::new(),
        preservation(0.0),
        0.0,
    );
    let mut session = PlaybackSession::new(media_id.clone(), None, orch);
    let (mut driver, updates) = driver();

    assert!(matches!(
        session.orchestrator.start(&mut driver, 0.0),
        OrchestratorOutcome::Loaded { attempt: 0, .. }
    ));
    let mut now = 1.0;
    let mut outcome = None;
    for _ in 0..MAX_FALLBACK_ATTEMPTS {
        confirm_started(&mut driver);
        session.orchestrator.tick(&mut driver, now);
        report_position(&mut driver, 125.0);
        session.orchestrator.tick(&mut driver, now + 0.25);
        fail(&mut driver);
        outcome = Some(session.orchestrator.tick(&mut driver, now + 0.5));
        now += 1.0;
    }
    assert!(matches!(
        outcome,
        Some(OrchestratorOutcome::Exhausted {
            attempts_used: MAX_FALLBACK_ATTEMPTS,
            ..
        })
    ));
    assert_eq!(loads(&driver).len(), MAX_FALLBACK_ATTEMPTS);
    assert!(updates.borrow().iter().all(|update| !update.finished));

    // Nothing was written: no progress row, no history.
    {
        let db = db.lock().unwrap();
        assert!(db
            .get_playback_progress(profile.id, &media_id, None)
            .unwrap()
            .is_none());
        assert!(!db.statistics(profile.id, 2_000).unwrap().has_history);
    }

    // The app's explicit checkpoint (pause/stop) is the write
    // path, and an unfinished position stays unfinished — it
    // does not become a watched mark.
    session
        .checkpoint(
            &service,
            &profile,
            WatchProgress::new(125.0, 3600.0).unwrap(),
        )
        .unwrap();
    let db = db.lock().unwrap();
    let saved = db
        .get_playback_progress(profile.id, &media_id, None)
        .unwrap()
        .expect("checkpoint wrote progress");
    assert!(saved.progress.is_in_progress());
    assert!(!saved.progress.is_finished());
    assert!(db.statistics(profile.id, 2_000).unwrap().has_history);
}
