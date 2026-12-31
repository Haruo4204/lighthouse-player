//! Fallback orchestrator: the executor that turns a
//! [`FallbackPlan`] into actual playback attempts.
//!
//! Before this module, selection produced a plan and the player
//! produced recovery actions, but nothing consumed the plan —
//! the glue lived in a cross-module test. The orchestrator owns
//! that loop:
//!
//! - It **owns the stream list**, so plan indices can never be
//!   invalidated by the caller reordering/dropping the slice
//!   (Team 6 T6-3, index-identity half).
//! - It **enforces** the hand-picked confirmation gate and the
//!   [`FallbackBudget`] wall-clock bound: the clock starts at the
//!   first failure of a sequence (never at playback start, so a
//!   mid-title failure after hours of playing still falls back),
//!   pauses while awaiting confirmation, bounds a stuck-loading
//!   attempt, and caps total attempts (SEL-1).
//! - It **refreshes preservation** from the driver at each
//!   failure, so a later attempt resumes where playback actually
//!   reached, not where the plan was made — max-only (H-3): a
//!   regressed report (gate refusal before the player ever
//!   loaded, an attempt that ignored resume and died near 0)
//!   never rewinds the resume point or clobbers the language
//!   preferences that go with it.
//! - Total failure is a terminal outcome, never a watched mark:
//!   history is only written via [`PlaybackSession::checkpoint`],
//!   which the app calls on pause/stop/finish.
//! - It is an explicit phase machine (`NotStarted` → `Running`
//!   ⇄ `AwaitingConfirmation` → `Terminal`): every entry point
//!   is guarded, so out-of-order calls from a frame loop + UI
//!   buttons (tick/confirm/decline before start, double-start,
//!   confirm while playing, anything after a terminal outcome)
//!   are idempotent no-ops that load nothing, latch no consent,
//!   and never overwrite a terminal outcome. That is what makes
//!   the bounded attempt count hold for *any* call order, not
//!   just the happy path (CB-1). One exception to "no-op":
//!   `tick` in `AwaitingConfirmation`/`Terminal` still ticks
//!   the driver (H-2) — the app ticks the player only through
//!   the orchestrator, so freezing the driver there froze
//!   replay-from-Ended and budget-exceeded-while-loading —
//!   but the latched outcome is re-reported and the plan does
//!   not advance, whatever state the driver then reports.
//!
//! The driver is a trait so this crate keeps its rule of not
//! depending on `lighthouse-player` at runtime; the app implements
//! [`PlaybackDriver`] over `lighthouse_player::Player` (gate → load →
//! restore continuity), and tests implement it over
//! `Player<FakeEngine>` — mock-engine proof, never claimed as
//! real libmpv verification.

use lighthouse_core::{MediaId, Profile, WatchProgress};

use crate::selection::{
    plan_fallback, recommend, FallbackAttempt, FallbackBudget, FallbackPlan, PlaybackPreservation,
    RecommendedPick, SelectionOrigin, StreamPreferences,
};
use crate::service::{MetadataService, ServiceError};
use crate::streams::ResolvedStream;

/// Driver-visible playback state (mirrors the player's, without
/// depending on it).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DriverState {
    #[default]
    Idle,
    Loading,
    Buffering,
    /// Engine-confirmed playback (not merely load-accepted).
    Playing,
    Paused,
    Ended,
    Error(String),
}

/// What the orchestrator needs from the real player. Implementors
/// must gate the stream (egress/classification) inside `load`
/// and restore track/sync/volume continuity inside `restore`;
/// `preservation` reports current position + language prefs.
pub trait PlaybackDriver {
    /// Gate + load `stream`, resuming at `resume_secs`. `Err` is
    /// a plain, already-redacted message.
    fn load(&mut self, stream: &ResolvedStream, resume_secs: f64) -> Result<(), String>;
    /// Advance engine events/watchdogs to monotonic `now_secs`.
    fn tick(&mut self, now_secs: f64);
    fn state(&self) -> DriverState;
    /// Current position + language preferences.
    fn preservation(&self) -> PlaybackPreservation;
    /// Re-apply preserved preferences after a fallback load.
    fn restore(&mut self, preservation: &PlaybackPreservation);
}

/// Result of starting/ticking/confirming the orchestrator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrchestratorOutcome {
    /// An attempt was loaded (not yet engine-confirmed).
    Loaded { attempt: usize, attribution: String },
    /// Engine confirmed playback on this attempt.
    Playing { attempt: usize, attribution: String },
    /// Still loading/buffering/paused; keep ticking.
    InProgress { attempt: usize },
    /// Hand-picked stream failed; a switch needs user consent.
    /// Nothing was loaded.
    AwaitingConfirmation {
        failed_attribution: String,
        next_attribution: String,
    },
    /// All bounded attempts failed. Never marks watched.
    Exhausted {
        attempts_used: usize,
        last_error: String,
    },
    /// The fallback wall-clock budget ran out before advancing.
    BudgetExceeded { attempts_used: usize },
    /// No eligible stream existed to start with.
    NoStreams,
    /// Playback ended normally.
    Ended,
}

/// Lifecycle phase; guards every public entry point (CB-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Constructed, `start` not yet called. Nothing loaded.
    NotStarted,
    /// An attempt is loaded (or being loaded/advanced).
    Running,
    /// Hand-picked attempt failed; only confirm/decline act on
    /// the plan (`tick` still drains the driver, H-2).
    AwaitingConfirmation,
    /// Terminal outcome latched; every call re-reports it
    /// (`tick` still drains the driver, H-2).
    Terminal,
}

/// Bounded fallback executor for one title.
#[derive(Debug)]
pub struct FallbackOrchestrator {
    streams: Vec<ResolvedStream>,
    plan: FallbackPlan,
    phase: Phase,
    /// Attempts actually loaded so far.
    attempts_used: usize,
    budget: FallbackBudget,
    confirmed: bool,
    terminal: Option<OrchestratorOutcome>,
}

impl FallbackOrchestrator {
    /// Plan fallback from `initial_index` and take ownership of
    /// `streams`. `preservation.position_secs` is where the
    /// first attempt starts (exact; the 3 s rewind applies only
    /// to fallback attempts).
    pub fn new(
        streams: Vec<ResolvedStream>,
        initial_index: usize,
        origin: SelectionOrigin,
        preferences: &StreamPreferences,
        mut preservation: PlaybackPreservation,
        now_secs: f64,
    ) -> Self {
        // CB-8: a non-finite/negative initial position (corrupt
        // persisted state) must never reach the driver as a
        // resume point — `f64::max` alone let `+inf` through.
        // Sanitizing here also covers `restore` and the fallback
        // resume; failure-time refresh validates the same way.
        if !preservation.position_secs.is_finite() || preservation.position_secs < 0.0 {
            preservation.position_secs = 0.0;
        }
        let plan = plan_fallback(&streams, initial_index, origin, preferences, preservation);
        // The budget clock does not start here (or at `start`):
        // `now_secs` is accepted for call-site symmetry, but only
        // the first failure stamps the sequence (SEL-1).
        let _ = now_secs;
        let budget = plan.budget();
        Self {
            streams,
            plan,
            phase: Phase::NotStarted,
            attempts_used: 0,
            budget,
            confirmed: false,
            terminal: None,
        }
    }

    /// Selection → orchestrator in one step: recommend the pick
    /// (AGG-04) and plan its bounded fallback. `None` when no
    /// stream is eligible.
    pub fn recommend_and_plan(
        streams: Vec<ResolvedStream>,
        preferences: &StreamPreferences,
        preservation: PlaybackPreservation,
        now_secs: f64,
    ) -> Option<(RecommendedPick, Self)> {
        let pick = recommend(&streams, preferences)?;
        let orchestrator = Self::new(
            streams,
            pick.index,
            SelectionOrigin::Auto,
            preferences,
            preservation,
            now_secs,
        );
        Some((pick, orchestrator))
    }

    pub fn plan(&self) -> &FallbackPlan {
        &self.plan
    }

    pub fn attempts_used(&self) -> usize {
        self.attempts_used
    }

    pub fn current_attempt(&self) -> Option<&FallbackAttempt> {
        self.attempts_used
            .checked_sub(1)
            .and_then(|index| self.plan.attempts.get(index))
    }

    /// Load the first attempt. Only valid in `NotStarted`;
    /// re-starting while running/awaiting/terminal is a no-op
    /// re-reporting the current outcome (and never resets the
    /// fallback budget clock).
    pub fn start<D: PlaybackDriver>(
        &mut self,
        driver: &mut D,
        now_secs: f64,
    ) -> OrchestratorOutcome {
        if self.phase != Phase::NotStarted {
            return self.current_outcome();
        }
        if self.plan.attempts.is_empty() {
            return self.finish(OrchestratorOutcome::NoStreams);
        }
        // Running before loading so a load-time rejection flows
        // through on_failure's phase transitions.
        self.phase = Phase::Running;
        let resume = self.plan.preservation.position_secs.max(0.0);
        self.load_attempt(driver, 0, resume, now_secs)
    }

    /// Advance playback; on engine error, advance the plan
    /// (auto), ask (hand-picked, unconfirmed), or terminate.
    /// Before `start` this is a no-op and the driver is not
    /// ticked: its (stale) state loads, latches, and terminates
    /// nothing. While awaiting confirmation and after a
    /// terminal outcome the driver IS still ticked (H-2: engine
    /// events/watchdogs keep draining, replay-from-Ended and a
    /// still-loading budget-exceeded attempt keep advancing in
    /// the player), but the latched outcome is re-reported and
    /// the plan never advances — a driver state change in
    /// those phases loads, latches, and terminates nothing.
    pub fn tick<D: PlaybackDriver>(
        &mut self,
        driver: &mut D,
        now_secs: f64,
    ) -> OrchestratorOutcome {
        if self.phase == Phase::NotStarted {
            return self.current_outcome();
        }
        driver.tick(now_secs);
        if self.phase != Phase::Running {
            return self.current_outcome();
        }
        let attempt = self.attempts_used.saturating_sub(1);
        match driver.state() {
            DriverState::Playing | DriverState::Paused => {
                // Engine-confirmed playback (or a user pause of it)
                // ends any failure sequence and clears the
                // stuck-loading bound: successful playback time is
                // never fallback-budget time (SEL-1).
                self.budget.record_playing();
                if matches!(driver.state(), DriverState::Playing) {
                    OrchestratorOutcome::Playing {
                        attempt,
                        attribution: self.attribution(attempt),
                    }
                } else {
                    OrchestratorOutcome::InProgress { attempt }
                }
            }
            DriverState::Ended => self.finish(OrchestratorOutcome::Ended),
            DriverState::Error(error) => self.on_failure(driver, now_secs, error),
            // Idle while an attempt is running means the engine
            // stopped underneath us (shutdown/death), not a user
            // stop — the app clears the orchestrator on stop, so
            // a tick here is never the user's back button. Treat
            // it as this attempt's failure: advance bounded, or
            // terminate with a clear message. Before this, Idle
            // after engine-confirmed playback returned
            // `InProgress` forever (the budget's loading bound
            // was cleared by `record_playing`).
            DriverState::Idle => self.on_failure(
                driver,
                now_secs,
                "The playback engine stopped unexpectedly. \
                 Try again, or pick another stream."
                    .into(),
            ),
            // Loading/Buffering after a load: a hung attempt
            // budgets out instead of waiting forever.
            _ if self.budget.is_exceeded(now_secs) => {
                self.finish(OrchestratorOutcome::BudgetExceeded {
                    attempts_used: self.attempts_used,
                })
            }
            _ => OrchestratorOutcome::InProgress { attempt },
        }
    }

    /// User consented to switching away from a hand-picked
    /// stream. Only valid while awaiting confirmation; anywhere
    /// else it is a no-op and latches no consent. Consent is
    /// per-title: once given, later failures of this title
    /// advance without asking again.
    pub fn confirm_switch<D: PlaybackDriver>(
        &mut self,
        driver: &mut D,
        now_secs: f64,
    ) -> OrchestratorOutcome {
        if self.phase != Phase::AwaitingConfirmation {
            return self.current_outcome();
        }
        self.confirmed = true;
        self.phase = Phase::Running;
        // Confirmation think-time was paused out of the budget.
        self.budget.resume(now_secs);
        self.advance(driver, now_secs, "confirmed switch".into())
    }

    /// User declined the switch: terminal, nothing more loads.
    /// Only valid while awaiting confirmation; anywhere else it
    /// is a no-op (in particular it cannot overwrite `Ended`).
    pub fn decline_switch(&mut self) -> OrchestratorOutcome {
        if self.phase != Phase::AwaitingConfirmation {
            return self.current_outcome();
        }
        self.finish(OrchestratorOutcome::Exhausted {
            attempts_used: self.attempts_used,
            last_error: "switch declined".into(),
        })
    }

    /// Outcome re-reported by out-of-phase calls: the latched
    /// terminal outcome, the pending confirmation question, or
    /// `InProgress` on the current (or not-yet-started) attempt.
    fn current_outcome(&self) -> OrchestratorOutcome {
        match self.phase {
            Phase::Terminal => self
                .terminal
                .clone()
                .unwrap_or(OrchestratorOutcome::InProgress { attempt: 0 }),
            Phase::AwaitingConfirmation => OrchestratorOutcome::AwaitingConfirmation {
                failed_attribution: self.attribution(self.attempts_used.saturating_sub(1)),
                next_attribution: self.attribution(self.attempts_used),
            },
            Phase::NotStarted => OrchestratorOutcome::InProgress { attempt: 0 },
            Phase::Running => OrchestratorOutcome::InProgress {
                attempt: self.attempts_used.saturating_sub(1),
            },
        }
    }

    fn attribution(&self, attempt: usize) -> String {
        self.plan
            .attempts
            .get(attempt)
            .map(|attempt| attempt.attribution.clone())
            .unwrap_or_default()
    }

    fn finish(&mut self, outcome: OrchestratorOutcome) -> OrchestratorOutcome {
        // First terminal outcome wins, forever.
        if let Some(existing) = &self.terminal {
            return existing.clone();
        }
        self.phase = Phase::Terminal;
        self.terminal = Some(outcome.clone());
        outcome
    }

    fn load_attempt<D: PlaybackDriver>(
        &mut self,
        driver: &mut D,
        attempt: usize,
        resume_secs: f64,
        now_secs: f64,
    ) -> OrchestratorOutcome {
        let Some(planned) = self.plan.attempts.get(attempt).cloned() else {
            return self.finish(OrchestratorOutcome::Exhausted {
                attempts_used: self.attempts_used,
                last_error: "plan exhausted".into(),
            });
        };
        if !self.budget.record_attempt(now_secs) {
            // Attempt cap vs spent clock (incl. non-finite time,
            // which fails closed): name the bound that bit.
            return if self.attempts_used >= self.plan.attempts.len() {
                self.finish(OrchestratorOutcome::Exhausted {
                    attempts_used: self.attempts_used,
                    last_error: "plan exhausted".into(),
                })
            } else {
                self.finish(OrchestratorOutcome::BudgetExceeded {
                    attempts_used: self.attempts_used,
                })
            };
        }
        let stream = &self.streams[planned.stream_index];
        self.attempts_used = attempt + 1;
        match driver.load(stream, resume_secs) {
            Ok(()) => {
                driver.restore(&self.plan.preservation);
                OrchestratorOutcome::Loaded {
                    attempt,
                    attribution: planned.attribution,
                }
            }
            // A load-time rejection counts as a failed attempt and
            // advances under the same bounds, timed at the actual
            // failure instant — not playback start. Recursion is
            // bounded by the attempt cap (at most 3 loads).
            Err(error) => self.on_failure(driver, now_secs, error),
        }
    }

    fn on_failure<D: PlaybackDriver>(
        &mut self,
        driver: &mut D,
        now_secs: f64,
        error: String,
    ) -> OrchestratorOutcome {
        // Refresh preservation from where playback actually got,
        // max-only (H-3): adopt the driver's report only when it
        // does not regress the stored position. A gate refusal
        // fails before the player ever loads (driver still at
        // 0) and a source that ignored resume dies near 0; both
        // previously overwrote e.g. a 1200 s resume with ~0, so
        // the fallback restarted the title. Language prefs ride
        // with the position: a regressed (stale) report must not
        // clobber them either, and an advancing report adopts
        // both together. No explicit-seek signal reaches the
        // orchestrator, so the floor holds even after a
        // seek-back — losing a seek is recoverable, losing the
        // resume point is the Continue Watching promise.
        // Non-finite reports never adopt (CB-8); the stored
        // position is sanitized at construction, so the `>=`
        // comparison is always against a finite floor.
        let current = driver.preservation();
        if current.position_secs.is_finite()
            && current.position_secs >= self.plan.preservation.position_secs
        {
            self.plan.preservation = current;
        }
        if self.attempts_used >= self.plan.attempts.len() {
            return self.finish(OrchestratorOutcome::Exhausted {
                attempts_used: self.attempts_used,
                last_error: error,
            });
        }
        // First failure of a sequence stamps the budget clock;
        // later failures do not extend it.
        self.budget.record_failure(now_secs);
        if self.plan.requires_confirmation && !self.confirmed {
            self.budget.pause(now_secs);
            self.phase = Phase::AwaitingConfirmation;
            return self.current_outcome();
        }
        self.advance(driver, now_secs, error)
    }

    fn advance<D: PlaybackDriver>(
        &mut self,
        driver: &mut D,
        now_secs: f64,
        error: String,
    ) -> OrchestratorOutcome {
        if self.budget.is_exceeded(now_secs) {
            return self.finish(OrchestratorOutcome::BudgetExceeded {
                attempts_used: self.attempts_used,
            });
        }
        if self.attempts_used >= self.plan.attempts.len() {
            return self.finish(OrchestratorOutcome::Exhausted {
                attempts_used: self.attempts_used,
                last_error: error,
            });
        }
        let resume = self.plan.preservation.resume_position_secs();
        // Preservation is sanitized on entry/refresh; guard the
        // computed resume anyway so inf/NaN can never be loaded.
        let resume = if resume.is_finite() {
            resume.max(0.0)
        } else {
            0.0
        };
        self.load_attempt(driver, self.attempts_used, resume, now_secs)
    }
}

/// One title's playback session: orchestrator + the identity
/// watch-history/Next Up are keyed by (requested/library ID,
/// never an addon-claimed alias).
#[derive(Debug)]
pub struct PlaybackSession {
    pub media_id: MediaId,
    pub episode: Option<(u32, u32)>,
    pub orchestrator: FallbackOrchestrator,
}

impl PlaybackSession {
    pub fn new(
        media_id: MediaId,
        episode: Option<(u32, u32)>,
        orchestrator: FallbackOrchestrator,
    ) -> Self {
        Self {
            media_id,
            episode,
            orchestrator,
        }
    }

    /// Record watch history + progress (pause/stop/finish).
    /// This is the single write path the app must call; fallback
    /// exhaustion must NOT call it with a finished position.
    pub fn checkpoint(
        &self,
        service: &MetadataService,
        profile: &Profile,
        progress: WatchProgress,
    ) -> Result<i64, ServiceError> {
        service.record_watch(profile, &self.media_id, self.episode, progress)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams::Seekability;
    use url::Url;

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
        vec![
            stream("a", "cdn1.example.org", 1080),
            stream("b", "cdn2.example.org", 720),
            stream("c", "cdn3.example.org", 480),
            stream("d", "cdn4.example.org", 360),
        ]
    }

    fn preservation(position: f64) -> PlaybackPreservation {
        PlaybackPreservation {
            position_secs: position,
            audio_language: Some("eng".into()),
            subtitle_language: Some("ara".into()),
            subtitles_off: false,
        }
    }

    #[derive(Default)]
    struct FakeDriver {
        loads: Vec<(String, f64)>,
        state: DriverState,
        position: f64,
        restored: usize,
        ticks: usize,
        /// Next N loads fail gate-style (before any playback).
        load_failures_remaining: usize,
        /// Full preservation report, when a test needs prefs
        /// that differ from the fixture defaults.
        preservation_override: Option<PlaybackPreservation>,
    }

    impl PlaybackDriver for FakeDriver {
        fn load(&mut self, stream: &ResolvedStream, resume_secs: f64) -> Result<(), String> {
            self.loads
                .push((stream.host().unwrap_or_default().into(), resume_secs));
            if self.load_failures_remaining > 0 {
                self.load_failures_remaining -= 1;
                return Err("gate refused".into());
            }
            self.state = DriverState::Loading;
            Ok(())
        }
        fn tick(&mut self, _now_secs: f64) {
            self.ticks += 1;
        }
        fn state(&self) -> DriverState {
            self.state.clone()
        }
        fn preservation(&self) -> PlaybackPreservation {
            self.preservation_override
                .clone()
                .unwrap_or_else(|| preservation(self.position))
        }
        fn restore(&mut self, _preservation: &PlaybackPreservation) {
            self.restored += 1;
        }
    }

    #[test]
    fn auto_fallback_advances_bounded_and_preserves_position() {
        let (pick, mut orch) = FallbackOrchestrator::recommend_and_plan(
            fixtures(),
            &StreamPreferences::new(),
            preservation(0.0),
            0.0,
        )
        .unwrap();
        assert_eq!(pick.index, 0);
        let mut driver = FakeDriver::default();
        assert!(matches!(
            orch.start(&mut driver, 0.0),
            OrchestratorOutcome::Loaded { attempt: 0, .. }
        ));
        driver.state = DriverState::Playing;
        assert!(matches!(
            orch.tick(&mut driver, 1.0),
            OrchestratorOutcome::Playing { attempt: 0, .. }
        ));
        // Fail at 125 s -> attempt 2 resumes 122, prefs restored.
        driver.position = 125.0;
        driver.state = DriverState::Error("reset".into());
        assert!(matches!(
            orch.tick(&mut driver, 2.0),
            OrchestratorOutcome::Loaded { attempt: 1, .. }
        ));
        assert_eq!(driver.loads[1].1, 122.0);
        assert_eq!(driver.restored, 2);
        // Fail again -> attempt 3; fail again -> exhausted, no 4th.
        driver.state = DriverState::Error("reset".into());
        assert!(matches!(
            orch.tick(&mut driver, 3.0),
            OrchestratorOutcome::Loaded { attempt: 2, .. }
        ));
        driver.state = DriverState::Error("reset".into());
        assert_eq!(
            orch.tick(&mut driver, 4.0),
            OrchestratorOutcome::Exhausted {
                attempts_used: 3,
                last_error: "reset".into()
            }
        );
        assert_eq!(driver.loads.len(), 3);
        // Terminal outcome is sticky.
        assert!(matches!(
            orch.tick(&mut driver, 5.0),
            OrchestratorOutcome::Exhausted { .. }
        ));
    }

    #[test]
    fn hand_picked_asks_before_switching() {
        let mut orch = FallbackOrchestrator::new(
            fixtures(),
            1,
            SelectionOrigin::HandPicked,
            &StreamPreferences::new(),
            preservation(60.0),
            0.0,
        );
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        assert_eq!(driver.loads[0].1, 60.0, "first attempt exact resume");
        driver.position = 60.0;
        driver.state = DriverState::Error("reset".into());
        assert!(matches!(
            orch.tick(&mut driver, 1.0),
            OrchestratorOutcome::AwaitingConfirmation { .. }
        ));
        assert_eq!(driver.loads.len(), 1, "no silent switch");
        assert!(matches!(
            orch.confirm_switch(&mut driver, 2.0),
            OrchestratorOutcome::Loaded { attempt: 1, .. }
        ));
        assert_eq!(driver.loads[1].1, 57.0);
    }

    #[test]
    fn budget_and_empty_are_terminal() {
        let mut orch = FallbackOrchestrator::new(
            fixtures(),
            0,
            SelectionOrigin::Auto,
            &StreamPreferences::new(),
            preservation(0.0),
            0.0,
        );
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        // SEL-1: the sequence clock starts at this first failure
        // (t=61), so the fallback still loads; the *next* failure
        // past the 60 s sequence budget terminates.
        driver.state = DriverState::Error("reset".into());
        assert!(matches!(
            orch.tick(&mut driver, 61.0),
            OrchestratorOutcome::Loaded { attempt: 1, .. }
        ));
        driver.state = DriverState::Error("reset".into());
        assert_eq!(
            orch.tick(&mut driver, 122.0),
            OrchestratorOutcome::BudgetExceeded { attempts_used: 2 }
        );
        assert_eq!(driver.loads.len(), 2);

        let (none_pick, mut empty) = (
            FallbackOrchestrator::recommend_and_plan(
                Vec::new(),
                &StreamPreferences::new(),
                preservation(0.0),
                0.0,
            )
            .is_none(),
            FallbackOrchestrator::new(
                Vec::new(),
                0,
                SelectionOrigin::Auto,
                &StreamPreferences::new(),
                preservation(0.0),
                0.0,
            ),
        );
        assert!(none_pick);
        assert_eq!(
            empty.start(&mut driver, 0.0),
            OrchestratorOutcome::NoStreams
        );
    }

    fn make_orch(origin: SelectionOrigin, position: f64) -> FallbackOrchestrator {
        FallbackOrchestrator::new(
            fixtures(),
            0,
            origin,
            &StreamPreferences::new(),
            preservation(position),
            0.0,
        )
    }

    /// CB-1: nothing may load, latch consent, or latch terminal
    /// before `start`, whatever the driver claims.
    #[test]
    fn calls_before_start_are_noops() {
        for origin in [SelectionOrigin::Auto, SelectionOrigin::HandPicked] {
            for state in [
                DriverState::Error("reset".into()),
                DriverState::Playing,
                DriverState::Ended,
            ] {
                let mut orch = make_orch(origin, 0.0);
                let mut driver = FakeDriver {
                    state,
                    ..FakeDriver::default()
                };
                assert_eq!(
                    orch.tick(&mut driver, 1.0),
                    OrchestratorOutcome::InProgress { attempt: 0 }
                );
                assert_eq!(
                    orch.confirm_switch(&mut driver, 1.0),
                    OrchestratorOutcome::InProgress { attempt: 0 }
                );
                assert_eq!(
                    orch.decline_switch(),
                    OrchestratorOutcome::InProgress { attempt: 0 }
                );
                assert!(driver.loads.is_empty(), "no load before start");
                assert_eq!(orch.attempts_used(), 0);
                // Still startable afterwards (nothing latched).
                assert!(matches!(
                    orch.start(&mut driver, 2.0),
                    OrchestratorOutcome::Loaded { attempt: 0, .. }
                ));
                assert_eq!(driver.loads.len(), 1);
            }
        }
        // A pre-start confirm must not pre-authorize a silent
        // switch of a hand-picked stream.
        let mut orch = make_orch(SelectionOrigin::HandPicked, 0.0);
        let mut driver = FakeDriver::default();
        orch.confirm_switch(&mut driver, 0.0);
        orch.start(&mut driver, 0.0);
        driver.state = DriverState::Error("reset".into());
        assert!(matches!(
            orch.tick(&mut driver, 1.0),
            OrchestratorOutcome::AwaitingConfirmation { .. }
        ));
        assert_eq!(driver.loads.len(), 1);
    }

    /// CB-1: while running, confirm/decline/re-start neither
    /// switch, terminate, reload, nor reset the budget clock.
    #[test]
    fn calls_while_running_are_noops() {
        let mut orch = make_orch(SelectionOrigin::HandPicked, 0.0);
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        driver.state = DriverState::Playing;
        for outcome in [
            orch.confirm_switch(&mut driver, 1.0),
            orch.decline_switch(),
            orch.start(&mut driver, 50.0),
        ] {
            assert_eq!(outcome, OrchestratorOutcome::InProgress { attempt: 0 });
        }
        assert_eq!(driver.loads.len(), 1);
        // Consent was not latched: failure still asks.
        driver.state = DriverState::Error("reset".into());
        assert!(matches!(
            orch.tick(&mut driver, 2.0),
            OrchestratorOutcome::AwaitingConfirmation { .. }
        ));
        assert_eq!(driver.loads.len(), 1);

        // Re-start neither reloads nor stamps/resets any clock:
        // a failure long after start still gets its fallback
        // (SEL-1), exactly one extra load.
        let mut orch = make_orch(SelectionOrigin::Auto, 0.0);
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        orch.start(&mut driver, 50.0);
        driver.state = DriverState::Playing;
        orch.tick(&mut driver, 3600.0);
        driver.state = DriverState::Error("reset".into());
        assert!(matches!(
            orch.tick(&mut driver, 3601.0),
            OrchestratorOutcome::Loaded { attempt: 1, .. }
        ));
        assert_eq!(driver.loads.len(), 2);
    }

    /// CB-1: while awaiting confirmation, tick/re-start re-report
    /// the pending question without loading; decline terminates.
    #[test]
    fn calls_while_awaiting_confirmation_are_idempotent() {
        let mut orch = make_orch(SelectionOrigin::HandPicked, 0.0);
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        driver.state = DriverState::Error("reset".into());
        let awaiting = orch.tick(&mut driver, 1.0);
        assert!(matches!(
            awaiting,
            OrchestratorOutcome::AwaitingConfirmation { .. }
        ));
        assert_eq!(orch.tick(&mut driver, 2.0), awaiting);
        assert_eq!(orch.start(&mut driver, 2.0), awaiting);
        assert_eq!(driver.loads.len(), 1);
        let declined = orch.decline_switch();
        assert_eq!(
            declined,
            OrchestratorOutcome::Exhausted {
                attempts_used: 1,
                last_error: "switch declined".into()
            }
        );
        // Terminal: nothing revives or overwrites it.
        assert_eq!(orch.confirm_switch(&mut driver, 3.0), declined);
        assert_eq!(orch.start(&mut driver, 3.0), declined);
        assert_eq!(orch.tick(&mut driver, 3.0), declined);
        assert_eq!(driver.loads.len(), 1);
    }

    /// CB-1: terminal outcomes (Exhausted, Ended) are sticky
    /// across every entry point; no extra load ever happens.
    #[test]
    fn terminal_outcomes_are_sticky_across_entry_points() {
        let mut orch = make_orch(SelectionOrigin::Auto, 0.0);
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        let mut terminal = None;
        for now in 1..=3 {
            driver.state = DriverState::Error("reset".into());
            terminal = Some(orch.tick(&mut driver, f64::from(now)));
        }
        let exhausted = terminal.unwrap();
        assert!(matches!(
            exhausted,
            OrchestratorOutcome::Exhausted {
                attempts_used: 3,
                ..
            }
        ));
        assert_eq!(orch.start(&mut driver, 4.0), exhausted);
        assert_eq!(orch.confirm_switch(&mut driver, 4.0), exhausted);
        assert_eq!(orch.decline_switch(), exhausted);
        assert_eq!(orch.tick(&mut driver, 4.0), exhausted);
        assert_eq!(driver.loads.len(), 3, "attempt bound holds");

        let mut orch = make_orch(SelectionOrigin::Auto, 0.0);
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        driver.state = DriverState::Ended;
        assert_eq!(orch.tick(&mut driver, 1.0), OrchestratorOutcome::Ended);
        assert_eq!(orch.decline_switch(), OrchestratorOutcome::Ended);
        assert_eq!(
            orch.confirm_switch(&mut driver, 2.0),
            OrchestratorOutcome::Ended
        );
        assert_eq!(orch.start(&mut driver, 2.0), OrchestratorOutcome::Ended);
        assert_eq!(driver.loads.len(), 1);
    }

    /// CB-1: arbitrary op orderings never exceed the attempt
    /// bound and never move past a terminal outcome.
    #[test]
    fn random_op_sequences_respect_attempt_bound() {
        // Deterministic LCG; no new dependency for one property.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        for trial in 0..500 {
            let origin = if trial % 2 == 0 {
                SelectionOrigin::Auto
            } else {
                SelectionOrigin::HandPicked
            };
            let mut orch = make_orch(origin, 30.0);
            let mut driver = FakeDriver {
                position: 30.0,
                ..FakeDriver::default()
            };
            let mut terminal: Option<OrchestratorOutcome> = None;
            for step in 0..40 {
                let now = f64::from(step);
                let outcome = match next() % 6 {
                    0 => orch.start(&mut driver, now),
                    1 => {
                        driver.state = DriverState::Error("reset".into());
                        orch.tick(&mut driver, now)
                    }
                    2 => {
                        driver.state = DriverState::Playing;
                        orch.tick(&mut driver, now)
                    }
                    3 => orch.confirm_switch(&mut driver, now),
                    4 => orch.decline_switch(),
                    _ => {
                        driver.state = DriverState::Ended;
                        orch.tick(&mut driver, now)
                    }
                };
                assert!(
                    driver.loads.len() <= 3,
                    "trial {trial} step {step}: {} loads",
                    driver.loads.len()
                );
                assert_eq!(driver.loads.len(), orch.attempts_used());
                if let Some(sticky) = &terminal {
                    assert_eq!(&outcome, sticky, "trial {trial} step {step}");
                } else if matches!(
                    outcome,
                    OrchestratorOutcome::Exhausted { .. }
                        | OrchestratorOutcome::BudgetExceeded { .. }
                        | OrchestratorOutcome::NoStreams
                        | OrchestratorOutcome::Ended
                ) {
                    terminal = Some(outcome);
                }
            }
        }
    }

    /// SEL-1: budget runs from the first failure of a sequence —
    /// long successful playback and slow hand-picked consent do
    /// not consume it; stuck loading budgets out; a sequence that
    /// itself runs past the budget terminates; non-finite time
    /// fails closed. (The budget type existed in selection but
    /// the orchestrator measured from playback start.)
    #[test]
    fn budget_starts_at_first_failure_not_playback_start() {
        // Hour of playing, then failure: fallback loads.
        let mut orch = make_orch(SelectionOrigin::Auto, 0.0);
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        driver.state = DriverState::Playing;
        assert!(matches!(
            orch.tick(&mut driver, 3600.0),
            OrchestratorOutcome::Playing { attempt: 0, .. }
        ));
        driver.position = 3600.0;
        driver.state = DriverState::Error("reset".into());
        assert!(matches!(
            orch.tick(&mut driver, 3601.0),
            OrchestratorOutcome::Loaded { attempt: 1, .. }
        ));
        // Recovery, then a second mid-title failure much later:
        // fresh sequence clock, third (last) attempt loads.
        driver.state = DriverState::Playing;
        orch.tick(&mut driver, 7200.0);
        driver.state = DriverState::Error("reset".into());
        assert!(matches!(
            orch.tick(&mut driver, 7201.0),
            OrchestratorOutcome::Loaded { attempt: 2, .. }
        ));
        assert_eq!(driver.loads.len(), 3);

        // Slow consent: think-time is paused out.
        let mut orch = make_orch(SelectionOrigin::HandPicked, 0.0);
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        driver.state = DriverState::Error("reset".into());
        assert!(matches!(
            orch.tick(&mut driver, 1.0),
            OrchestratorOutcome::AwaitingConfirmation { .. }
        ));
        assert!(matches!(
            orch.confirm_switch(&mut driver, 10_000.0),
            OrchestratorOutcome::Loaded { attempt: 1, .. }
        ));

        // Stuck loading budgets out on tick, terminally.
        let mut orch = make_orch(SelectionOrigin::Auto, 0.0);
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        driver.state = DriverState::Loading;
        assert_eq!(
            orch.tick(&mut driver, 60.0),
            OrchestratorOutcome::InProgress { attempt: 0 }
        );
        assert_eq!(
            orch.tick(&mut driver, 61.0),
            OrchestratorOutcome::BudgetExceeded { attempts_used: 1 }
        );
        assert_eq!(
            orch.tick(&mut driver, 62.0),
            OrchestratorOutcome::BudgetExceeded { attempts_used: 1 }
        );
        assert_eq!(driver.loads.len(), 1);

        // Paused playback is not stuck loading.
        let mut orch = make_orch(SelectionOrigin::Auto, 0.0);
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        driver.state = DriverState::Paused;
        assert_eq!(
            orch.tick(&mut driver, 86_400.0),
            OrchestratorOutcome::InProgress { attempt: 0 }
        );
        driver.state = DriverState::Error("reset".into());
        assert!(matches!(
            orch.tick(&mut driver, 86_401.0),
            OrchestratorOutcome::Loaded { attempt: 1, .. }
        ));

        // Non-finite time fails closed, never unbounded.
        let mut orch = make_orch(SelectionOrigin::Auto, 0.0);
        let mut driver = FakeDriver::default();
        assert_eq!(
            orch.start(&mut driver, f64::NAN),
            OrchestratorOutcome::BudgetExceeded { attempts_used: 0 }
        );
        assert!(driver.loads.is_empty());
    }

    /// CB-8: a non-finite initial position never reaches the
    /// driver as a resume point (inf previously passed through).
    #[test]
    fn non_finite_initial_position_resumes_at_zero() {
        for position in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -5.0] {
            let mut orch = make_orch(SelectionOrigin::Auto, position);
            assert_eq!(orch.plan().preservation.position_secs, 0.0);
            // Even a non-finite driver-reported position on
            // failure must not poison the fallback resume.
            let mut driver = FakeDriver {
                position: f64::INFINITY,
                ..FakeDriver::default()
            };
            orch.start(&mut driver, 0.0);
            assert_eq!(driver.loads[0].1, 0.0);
            driver.state = DriverState::Error("reset".into());
            orch.tick(&mut driver, 1.0);
            assert_eq!(driver.loads[1].1, 0.0);
            assert!(driver.loads.iter().all(|(_, resume)| resume.is_finite()));
        }
    }

    /// H-2: `tick` while awaiting confirmation and after a
    /// terminal outcome still ticks the driver (events/watchdogs
    /// drain; replay-from-Ended advances in the player) but
    /// re-reports the latched outcome and never advances the
    /// plan, whatever state the driver then reports. Before
    /// `start` the driver is still not ticked (CB-1).
    #[test]
    fn tick_still_drives_driver_while_awaiting_and_terminal() {
        // NotStarted: no driver tick, nothing latched.
        let mut orch = make_orch(SelectionOrigin::Auto, 0.0);
        let mut driver = FakeDriver::default();
        assert_eq!(
            orch.tick(&mut driver, 1.0),
            OrchestratorOutcome::InProgress { attempt: 0 }
        );
        assert_eq!(driver.ticks, 0, "no driver tick before start");

        // AwaitingConfirmation: driver ticks, question latched.
        let mut orch = make_orch(SelectionOrigin::HandPicked, 60.0);
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        driver.position = 60.0;
        driver.state = DriverState::Error("reset".into());
        let awaiting = orch.tick(&mut driver, 1.0);
        assert!(matches!(
            awaiting,
            OrchestratorOutcome::AwaitingConfirmation { .. }
        ));
        let ticks_at_awaiting = driver.ticks;
        for state in [
            DriverState::Playing,
            DriverState::Error("reset".into()),
            DriverState::Ended,
        ] {
            driver.state = state;
            assert_eq!(orch.tick(&mut driver, 2.0), awaiting);
        }
        assert_eq!(driver.ticks, ticks_at_awaiting + 3);
        assert_eq!(driver.loads.len(), 1, "latched tick loads nothing");
        // The pending question still works afterwards.
        assert!(matches!(
            orch.confirm_switch(&mut driver, 3.0),
            OrchestratorOutcome::Loaded { attempt: 1, .. }
        ));

        // Terminal Ended: replay (driver back to Loading/Playing)
        // keeps ticking; outcome stays Ended, no fallback load.
        let mut orch = make_orch(SelectionOrigin::Auto, 0.0);
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        driver.state = DriverState::Ended;
        assert_eq!(orch.tick(&mut driver, 1.0), OrchestratorOutcome::Ended);
        let ticks_at_terminal = driver.ticks;
        for state in [
            DriverState::Loading,
            DriverState::Playing,
            DriverState::Error("reset".into()),
        ] {
            driver.state = state;
            assert_eq!(orch.tick(&mut driver, 2.0), OrchestratorOutcome::Ended);
        }
        assert_eq!(driver.ticks, ticks_at_terminal + 3);
        assert_eq!(driver.loads.len(), 1, "terminal tick loads nothing");

        // Terminal BudgetExceeded while still loading: the engine
        // may yet start; ticking continues, outcome stays latched.
        let mut orch = make_orch(SelectionOrigin::Auto, 0.0);
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        driver.state = DriverState::Loading;
        let exceeded = orch.tick(&mut driver, 61.0);
        assert_eq!(
            exceeded,
            OrchestratorOutcome::BudgetExceeded { attempts_used: 1 }
        );
        let ticks_at_exceeded = driver.ticks;
        driver.state = DriverState::Playing;
        assert_eq!(orch.tick(&mut driver, 62.0), exceeded);
        assert_eq!(driver.ticks, ticks_at_exceeded + 1);
        assert_eq!(driver.loads.len(), 1);
    }

    /// H-3: failure-time preservation is max-only. A gate
    /// refusal (driver still at 0) and a regressed attempt
    /// (ignored resume, died at 5 s) must not rewind a 1200 s
    /// resume or clobber its language prefs; an advancing
    /// report still adopts position and prefs together.
    #[test]
    fn failure_preservation_is_max_only() {
        // Gate refusal on the first load: fallback resumes at
        // 1197 (1200 − 3 s rewind), not 0.
        let mut orch = make_orch(SelectionOrigin::Auto, 1200.0);
        let mut driver = FakeDriver {
            position: 0.0,
            load_failures_remaining: 1,
            ..FakeDriver::default()
        };
        assert!(matches!(
            orch.start(&mut driver, 0.0),
            OrchestratorOutcome::Loaded { attempt: 1, .. }
        ));
        assert_eq!(driver.loads[0].1, 1200.0, "first attempt exact resume");
        assert_eq!(driver.loads[1].1, 1197.0, "gate refusal keeps resume");
        assert_eq!(orch.plan().preservation.position_secs, 1200.0);

        // Regressed attempt with different prefs: neither the
        // position nor the prefs are adopted.
        let mut orch = make_orch(SelectionOrigin::Auto, 1200.0);
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        driver.preservation_override = Some(PlaybackPreservation {
            position_secs: 5.0,
            audio_language: Some("fra".into()),
            subtitle_language: None,
            subtitles_off: true,
        });
        driver.state = DriverState::Error("reset".into());
        assert!(matches!(
            orch.tick(&mut driver, 1.0),
            OrchestratorOutcome::Loaded { attempt: 1, .. }
        ));
        assert_eq!(driver.loads[1].1, 1197.0, "regression keeps resume");
        let kept = &orch.plan().preservation;
        assert_eq!(kept.position_secs, 1200.0);
        assert_eq!(kept.audio_language.as_deref(), Some("eng"));
        assert_eq!(kept.subtitle_language.as_deref(), Some("ara"));
        assert!(!kept.subtitles_off);

        // Advancing report: position and prefs adopt together,
        // next attempt resumes from the new position.
        driver.preservation_override = Some(PlaybackPreservation {
            position_secs: 1300.0,
            audio_language: Some("fra".into()),
            subtitle_language: None,
            subtitles_off: true,
        });
        driver.state = DriverState::Error("reset".into());
        assert!(matches!(
            orch.tick(&mut driver, 2.0),
            OrchestratorOutcome::Loaded { attempt: 2, .. }
        ));
        assert_eq!(driver.loads[2].1, 1297.0);
        let adopted = &orch.plan().preservation;
        assert_eq!(adopted.position_secs, 1300.0);
        assert_eq!(adopted.audio_language.as_deref(), Some("fra"));
        assert!(adopted.subtitles_off);
    }

    /// Idle while running (engine shutdown/death after playing)
    /// is this attempt's failure — bounded fallback with resume
    /// preserved, then a clear terminal message — never
    /// `InProgress` forever. (User stop clears the orchestrator
    /// in the app, so this cannot fire behind the back button.)
    #[test]
    fn idle_while_running_advances_fallback_then_exhausts_clearly() {
        let mut orch = make_orch(SelectionOrigin::Auto, 0.0);
        let mut driver = FakeDriver::default();
        orch.start(&mut driver, 0.0);
        driver.state = DriverState::Playing;
        assert!(matches!(
            orch.tick(&mut driver, 1.0),
            OrchestratorOutcome::Playing { attempt: 0, .. }
        ));
        driver.position = 125.0;
        driver.state = DriverState::Idle;
        assert!(matches!(
            orch.tick(&mut driver, 3600.0),
            OrchestratorOutcome::Loaded { attempt: 1, .. }
        ));
        assert_eq!(
            driver.loads[1].1, 122.0,
            "resume preserved on Idle fallback"
        );
        driver.state = DriverState::Idle;
        assert!(matches!(
            orch.tick(&mut driver, 3601.0),
            OrchestratorOutcome::Loaded { attempt: 2, .. }
        ));
        driver.state = DriverState::Idle;
        match orch.tick(&mut driver, 3602.0) {
            OrchestratorOutcome::Exhausted {
                attempts_used,
                last_error,
            } => {
                assert_eq!(attempts_used, 3);
                assert!(last_error.contains("engine stopped"), "{last_error}");
            }
            other => panic!("expected Exhausted, got {other:?}"),
        }
        assert_eq!(driver.loads.len(), 3, "attempt bound holds");
    }
}
