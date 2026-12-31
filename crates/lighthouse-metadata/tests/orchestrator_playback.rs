//! Orchestrator -> real `Player` state machine (FakeEngine).
//!
//! This is the executor path the app drives: selection recommends,
//! [`FallbackOrchestrator`] loads through the player gate, engine
//! confirmation promotes to Playing, failure advances the bounded
//! plan preserving position/prefs, hand-picked asks first.
//! Mock-engine proof only — real libmpv DLL playback is
//! UNVERIFIED (Team 2 / Windows session).

use std::cell::RefCell;
use std::rc::Rc;

use lighthouse_metadata::{
    DriverState, FallbackOrchestrator, OrchestratorOutcome, PlaybackDriver, PlaybackPreservation,
    ResolvedStream, ResolvedSubtitle, Seekability, SelectionOrigin, StreamPreferences,
};
use lighthouse_player::{
    EngineEvent, FakeCommand, FakeEngine, GatedStream, Player, PlayerState, ProgressUpdate,
    QueueItem, SubtitlePreference, TrackPreferences,
};
use url::Url;

type TestPlayer = Player<FakeEngine, Box<dyn FnMut(&ProgressUpdate)>>;

/// The adapter the app implements over its player (patch note in
/// remediation evidence): gate inside load, continuity restore,
/// preservation from continuity.
struct PlayerDriver {
    player: TestPlayer,
    now: f64,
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
        self.now = now_secs;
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
    fn restore(&mut self, _preservation: &PlaybackPreservation) {
        let continuity = self.player.continuity();
        let _ = self.player.restore_continuity(&continuity);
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

fn fixtures() -> Vec<ResolvedStream> {
    let mut with_subs = stream("b", "cdn2.example.org", 1080);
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
        stream("a", "cdn1.example.org", 2160),
        with_subs,
        stream("c", "cdn3.example.org", 720),
        stream("d", "cdn4.example.org", 480),
    ]
}

fn driver() -> (PlayerDriver, Rc<RefCell<Vec<ProgressUpdate>>>) {
    let updates = Rc::new(RefCell::new(Vec::new()));
    let sink_updates = Rc::clone(&updates);
    let sink: Box<dyn FnMut(&ProgressUpdate)> =
        Box::new(move |update| sink_updates.borrow_mut().push(update.clone()));
    (
        PlayerDriver {
            player: Player::new(FakeEngine::new(), sink),
            now: 0.0,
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

#[test]
fn orchestrator_auto_pick_failure_fallback_exhaustion() {
    let prefs = StreamPreferences {
        preferred_subtitle_languages: vec!["ar".into()],
        ..StreamPreferences::new()
    };
    let preservation = PlaybackPreservation {
        position_secs: 0.0,
        audio_language: Some("eng".into()),
        subtitle_language: Some("ara".into()),
        subtitles_off: false,
    };
    let (pick, mut orch) =
        FallbackOrchestrator::recommend_and_plan(fixtures(), &prefs, preservation, 0.0).unwrap();
    assert_eq!(pick.index, 1, "1080p + Arabic subs is the auto-pick");

    let (mut driver, updates) = driver();
    driver.player.set_preferences(TrackPreferences {
        audio_language: Some("eng".into()),
        subtitle: SubtitlePreference::Language("ara".into()),
        forced_subtitles: true,
        prefer_sdh: false,
    });
    assert!(matches!(
        orch.start(&mut driver, 0.0),
        OrchestratorOutcome::Loaded { attempt: 0, .. }
    ));
    // Load accepted is not Playing until engine confirms.
    assert!(matches!(
        orch.tick(&mut driver, 0.5),
        OrchestratorOutcome::InProgress { attempt: 0 }
    ));
    confirm_started(&mut driver);
    assert!(matches!(
        orch.tick(&mut driver, 1.0),
        OrchestratorOutcome::Playing { attempt: 0, .. }
    ));
    driver
        .player
        .engine_mut()
        .push_event(EngineEvent::Position {
            position_secs: 125.0,
            duration_secs: 3600.0,
        });
    orch.tick(&mut driver, 2.0);
    driver
        .player
        .engine_mut()
        .push_event(EngineEvent::Error("connection reset".into()));
    assert!(matches!(
        orch.tick(&mut driver, 3.0),
        OrchestratorOutcome::Loaded { attempt: 1, .. }
    ));
    assert_eq!(loads(&driver)[1].1, 122.0, "125 - 3s rewind");
    assert_eq!(
        driver.player.preferences().subtitle,
        SubtitlePreference::Language("ara".into())
    );
    // Exhaust remaining attempts; no fourth load, never finished.
    for now in [4.0, 5.0] {
        confirm_started(&mut driver);
        orch.tick(&mut driver, now);
        driver
            .player
            .engine_mut()
            .push_event(EngineEvent::Error("connection reset".into()));
        orch.tick(&mut driver, now + 0.5);
    }
    assert_eq!(loads(&driver).len(), 3);
    assert!(updates.borrow().iter().all(|update| !update.finished));
}

#[test]
fn orchestrator_hand_picked_requires_confirmation() {
    let preservation = PlaybackPreservation {
        position_secs: 60.0,
        audio_language: None,
        subtitle_language: None,
        subtitles_off: false,
    };
    let mut orch = FallbackOrchestrator::new(
        fixtures(),
        2,
        SelectionOrigin::HandPicked,
        &StreamPreferences::new(),
        preservation,
        0.0,
    );
    let (mut driver, _updates) = driver();
    orch.start(&mut driver, 0.0);
    confirm_started(&mut driver);
    orch.tick(&mut driver, 1.0);
    driver
        .player
        .engine_mut()
        .push_event(EngineEvent::Error("connection reset".into()));
    assert!(matches!(
        orch.tick(&mut driver, 2.0),
        OrchestratorOutcome::AwaitingConfirmation { .. }
    ));
    assert_eq!(loads(&driver).len(), 1, "no silent switch");
    assert!(matches!(
        orch.confirm_switch(&mut driver, 3.0),
        OrchestratorOutcome::Loaded { attempt: 1, .. }
    ));
    assert_eq!(loads(&driver).len(), 2);
}
