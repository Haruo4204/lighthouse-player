//! Progress persistence policy, crash-safe resume, and bounded
//! stream auto-fallback (SPI-03, Workstream A).
//!
//! Pure decisions only: the app owns the database and the stream
//! list; this module decides *where* to resume, *when* a save is
//! due, and *how* a failed stream falls back (≤3 attempts) while
//! preserving position, track preferences, sync offsets, and
//! volume/mute/speed intent.

use lighthouse_core::{is_finished, WatchProgress};

use crate::state::PlaybackControls;
use crate::sync::{AudioDelay, SubtitleSync};
use crate::tracks::TrackPreferences;

/// Don't resume into the first seconds — starting over is what
/// the user means when they stopped at 0:03. Single-sourced in
/// core so Next Up / continue-watching / load decisions can
/// never drift apart on the floor.
pub const MIN_RESUME_SECS: f64 = lighthouse_core::MIN_RESUME_POSITION_SECS;
/// Periodic save cadence: at most this much position advance…
pub const SAVE_POSITION_INTERVAL_SECS: f64 = 10.0;
/// …or this much wall time while playing (slow speed must not
/// stretch crash loss: at 0.25×, 10 s of position is 40 s wall).
/// Crash loss is therefore bounded by ~10 s of *content*.
pub const SAVE_WALL_INTERVAL_SECS: f64 = 15.0;
/// Auto-fallback attempts per title (Workstream A: ≤3).
pub const MAX_FALLBACK_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ResumeDecision {
    StartFromBeginning,
    ResumeAt(f64),
    /// Saved progress is inside the finished clamp: restart and
    /// let the caller clear/mark finished rather than resuming
    /// into the credits and instantly ending.
    RestartFinished,
}

/// Decide where a load starts from saved progress. Corrupt values
/// (NaN, negative, past-the-end) restart safely; a finished title
/// restarts; a barely-started title restarts.
pub fn resume_decision(saved: Option<&WatchProgress>) -> ResumeDecision {
    let Some(saved) = saved else {
        return ResumeDecision::StartFromBeginning;
    };
    let (position, duration) = (saved.position_secs, saved.duration_secs);
    if !position.is_finite() || position < MIN_RESUME_SECS {
        return ResumeDecision::StartFromBeginning;
    }
    // A negative/non-finite duration is corrupt, not "unknown"
    // (unknown is exactly 0): resuming at an unverifiable
    // position could seek past the real end of a short cut.
    if !duration.is_finite() || duration < 0.0 {
        return ResumeDecision::StartFromBeginning;
    }
    if duration > 0.0 && (position >= duration || is_finished(position, duration)) {
        return ResumeDecision::RestartFinished;
    }
    ResumeDecision::ResumeAt(position)
}

/// Is a periodic save due? Position-advance OR wall-time, and
/// only when the position actually moved (paused/idle saves are
/// the caller's explicit pause/stop saves, not periodic churn).
pub fn periodic_save_due(
    last_saved_position: f64,
    last_saved_at_secs: f64,
    position_secs: f64,
    now_secs: f64,
) -> bool {
    if !position_secs.is_finite()
        || !last_saved_position.is_finite()
        || !now_secs.is_finite()
        || !last_saved_at_secs.is_finite()
        || (position_secs - last_saved_position).abs() < 1.0
    {
        return false;
    }
    position_secs - last_saved_position >= SAVE_POSITION_INTERVAL_SECS
        || now_secs - last_saved_at_secs >= SAVE_WALL_INTERVAL_SECS
}

/// Everything a stream fallback must preserve so switching source
/// mid-title is invisible except for the picture returning:
/// position, separate audio/subtitle preferences, both sync
/// corrections, and the full volume/mute/speed intent
/// (Workstream A, CTL-2). Mute rides here, not just in the live
/// player: continuity restored into a *fresh* player (whose
/// defaults are unmuted) must not turn sound back on.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackContinuity {
    pub position_secs: f64,
    pub preferences: TrackPreferences,
    pub subtitle_sync: SubtitleSync,
    pub audio_delay: AudioDelay,
    pub volume: f64,
    /// Muted intent at capture time. `volume` stays the hidden
    /// volume / unmute restore target while muted (CTL-7).
    pub muted: bool,
    pub speed: f64,
}

impl Default for PlaybackContinuity {
    /// Backward-compatible defaults: position 0, default track
    /// preferences and sync, and the [`PlaybackControls`]
    /// defaults (full volume, unmuted, 1×). Literals written
    /// before the `muted` field existed keep their meaning by
    /// adding `..PlaybackContinuity::default()` — unmuted, as
    /// they implicitly were.
    fn default() -> Self {
        let controls = PlaybackControls::default();
        Self {
            position_secs: 0.0,
            preferences: TrackPreferences::default(),
            subtitle_sync: SubtitleSync::default(),
            audio_delay: AudioDelay::default(),
            volume: controls.volume,
            muted: controls.muted,
            speed: controls.speed,
        }
    }
}

impl PlaybackContinuity {
    /// Capture the volume/mute/speed intent (the capture half of
    /// `Player::continuity`, fed from `Player::controls`).
    /// Stored verbatim: sanitizing is `Player::apply_controls`'
    /// job on restore (finite clamps, non-finite keeps the
    /// receiving player's intent, mute lands first / unmute
    /// last — 6710ef1), so capture must not pre-clamp or drop
    /// any part of the intent, mute included.
    pub fn capture_controls(&mut self, controls: PlaybackControls) {
        self.volume = controls.volume;
        self.muted = controls.muted;
        self.speed = controls.speed;
    }

    /// The captured volume/mute/speed intent, for restore via
    /// `Player::apply_controls` (the restore half of
    /// `Player::restore_continuity`). This — not the receiving
    /// player's current mute — decides whether sound is on
    /// after a fallback, in either direction.
    pub fn controls(&self) -> PlaybackControls {
        PlaybackControls {
            volume: self.volume,
            muted: self.muted,
            speed: self.speed,
        }
    }
}

/// Bounded auto-fallback across candidate streams for one title.
/// The caller supplies candidate indices in preference order; the
/// policy caps total attempts at [`MAX_FALLBACK_ATTEMPTS`],
/// never retries the same candidate twice, and carries the
/// continuity snapshot across every attempt.
#[derive(Debug, Clone)]
pub struct StreamFallback {
    candidates: Vec<usize>,
    tried: Vec<usize>,
    pub continuity: PlaybackContinuity,
}

impl StreamFallback {
    pub fn new(candidates: Vec<usize>, continuity: PlaybackContinuity) -> Self {
        Self {
            candidates,
            tried: Vec::new(),
            continuity,
        }
    }

    pub fn attempts_used(&self) -> u32 {
        self.tried.len() as u32
    }

    /// Next candidate to try, or `None` when the ≤3 budget or the
    /// candidate list is spent. Position in the continuity
    /// snapshot is updated by the caller before each attempt so
    /// fallback resumes where playback actually reached.
    pub fn next_candidate(&mut self) -> Option<usize> {
        if self.attempts_used() >= MAX_FALLBACK_ATTEMPTS {
            return None;
        }
        let next = self
            .candidates
            .iter()
            .copied()
            .find(|c| !self.tried.contains(c))?;
        self.tried.push(next);
        Some(next)
    }

    /// Record that an attempt reached `position_secs` before
    /// failing, so the next attempt resumes from there — never
    /// rewinding the user to the original resume point.
    /// Monotonic by design: a regressed attempt (ignored resume,
    /// restarted near 0) must not drag the snapshot back. The
    /// one legitimate rewind — an explicit user seek back —
    /// cannot be distinguished from regression by position
    /// alone, so a caller that knows the user sought back must
    /// assign `continuity.position_secs` directly instead of
    /// feeding the lower value here.
    pub fn note_progress(&mut self, position_secs: f64) {
        if position_secs.is_finite() && position_secs > self.continuity.position_secs {
            self.continuity.position_secs = position_secs;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracks::SubtitlePreference;

    fn progress(position: f64, duration: f64) -> WatchProgress {
        WatchProgress::new(position, duration).unwrap()
    }

    #[test]
    fn resume_decisions_cover_finished_and_corrupt() {
        assert_eq!(resume_decision(None), ResumeDecision::StartFromBeginning);
        assert_eq!(
            resume_decision(Some(&progress(3.0, 3600.0))),
            ResumeDecision::StartFromBeginning
        );
        assert_eq!(
            resume_decision(Some(&progress(1200.0, 3600.0))),
            ResumeDecision::ResumeAt(1200.0)
        );
        // Inside finished clamp (180 s of a 1 h title): restart.
        assert_eq!(
            resume_decision(Some(&progress(3550.0, 3600.0))),
            ResumeDecision::RestartFinished
        );
        // Past the end (corrupt / different cut): restart, never
        // seek beyond duration.
        assert_eq!(
            resume_decision(Some(&progress(7200.0, 3600.0))),
            ResumeDecision::RestartFinished
        );
        // Unknown duration: resume at position.
        assert_eq!(
            resume_decision(Some(&progress(1200.0, 0.0))),
            ResumeDecision::ResumeAt(1200.0)
        );
        // Corrupt duration (negative / non-finite, via a literal
        // that bypassed WatchProgress::new) is not "unknown":
        // restart rather than seek to an unverifiable position.
        for duration in [-1.0, f64::NAN, f64::INFINITY] {
            let corrupt = WatchProgress {
                position_secs: 1200.0,
                duration_secs: duration,
            };
            assert_eq!(
                resume_decision(Some(&corrupt)),
                ResumeDecision::StartFromBeginning,
                "duration {duration}"
            );
        }
        // The resume floor is core's, not a second copy.
        assert_eq!(MIN_RESUME_SECS, lighthouse_core::MIN_RESUME_POSITION_SECS);
    }

    #[test]
    fn periodic_save_bounds_crash_loss_at_any_speed() {
        // Normal speed: 10 s of position.
        assert!(periodic_save_due(100.0, 0.0, 110.0, 10.0));
        assert!(!periodic_save_due(100.0, 0.0, 105.0, 5.0));
        // 0.25x speed: only 3.75 s of position in 15 s wall — save
        // anyway so crash loss stays bounded in wall time too.
        assert!(periodic_save_due(100.0, 0.0, 103.75, 15.0));
        // No movement: no churn.
        assert!(!periodic_save_due(100.0, 0.0, 100.2, 3600.0));
        // Seek backwards counts as movement for explicit saves;
        // periodic requires forward advance or wall time.
        assert!(periodic_save_due(100.0, 0.0, 50.0, 15.0));
        // Non-finite bookkeeping never makes a save due (a NaN
        // last-saved position previously slipped past the
        // movement check and fired on wall time alone).
        assert!(!periodic_save_due(f64::NAN, 0.0, 100.0, 3600.0));
        assert!(!periodic_save_due(100.0, f64::NAN, 200.0, 3600.0));
        assert!(!periodic_save_due(100.0, 0.0, f64::NAN, 3600.0));
    }

    #[test]
    fn fallback_caps_at_three_and_preserves_continuity() {
        let continuity = PlaybackContinuity {
            position_secs: 600.0,
            preferences: TrackPreferences {
                audio_language: Some("ar".to_owned()),
                subtitle: SubtitlePreference::Off,
                forced_subtitles: false,
                prefer_sdh: false,
            },
            subtitle_sync: SubtitleSync::new(0.35, 1.043).unwrap(),
            audio_delay: AudioDelay {
                device_ms: 150,
                global_ms: 0,
                title_ms: 0,
            },
            volume: 40.0,
            muted: true,
            speed: 1.25,
        };
        let mut fallback = StreamFallback::new(vec![3, 1, 4, 1, 5, 9], continuity);
        assert_eq!(fallback.next_candidate(), Some(3));
        fallback.note_progress(640.0);
        assert_eq!(fallback.next_candidate(), Some(1));
        assert_eq!(fallback.next_candidate(), Some(4));
        // Budget spent: no fourth attempt even with candidates left.
        assert_eq!(fallback.next_candidate(), None);
        assert_eq!(fallback.attempts_used(), 3);
        // Continuity preserved and position only moved forward.
        assert_eq!(fallback.continuity.position_secs, 640.0);
        assert_eq!(
            fallback.continuity.preferences.subtitle,
            SubtitlePreference::Off
        );
        assert_eq!(fallback.continuity.audio_delay.total_ms(), 150);
        // Mute is continuity, not per-session state: a muted
        // fallback must never come back with sound on (CTL-2).
        assert!(fallback.continuity.muted);
        assert_eq!(fallback.continuity.volume, 40.0);
        fallback.note_progress(100.0);
        assert_eq!(fallback.continuity.position_secs, 640.0);
    }

    #[test]
    fn continuity_defaults_are_backward_compatible_and_unmuted() {
        // Pre-muted-field literals keep compiling via
        // `..Default::default()` and mean what they meant before:
        // the PlaybackControls defaults (full volume, unmuted, 1x).
        let legacy = PlaybackContinuity {
            position_secs: 600.0,
            volume: 40.0,
            speed: 1.25,
            ..PlaybackContinuity::default()
        };
        assert!(!legacy.muted);
        let default = PlaybackContinuity::default();
        assert_eq!(default.position_secs, 0.0);
        assert_eq!(
            default.controls(),
            crate::state::PlaybackControls::default()
        );
        assert!(!default.muted);
    }

    #[test]
    fn continuity_captures_and_restores_controls_including_mute() {
        // Capture side (Player::continuity): the whole controls
        // intent lands in the snapshot, mute included, with the
        // hidden volume kept as the unmute restore target.
        let mut continuity = PlaybackContinuity::default();
        continuity.capture_controls(crate::state::PlaybackControls {
            volume: 35.0,
            muted: true,
            speed: 1.5,
        });
        assert_eq!(
            (continuity.volume, continuity.muted, continuity.speed),
            (35.0, true, 1.5)
        );

        // Restore side (Player::restore_continuity): handing
        // `controls()` to `apply_controls` on a fresh, unmuted
        // player must reproduce the muted intent exactly — the
        // old preserve-current-mute behaviour lost it there.
        assert_eq!(
            continuity.controls(),
            crate::state::PlaybackControls {
                volume: 35.0,
                muted: true,
                speed: 1.5,
            }
        );

        // And an unmuted snapshot restores unmuted, not stuck
        // muted by whatever the receiving player had.
        continuity.capture_controls(crate::state::PlaybackControls {
            volume: 80.0,
            muted: false,
            speed: 1.0,
        });
        assert!(!continuity.controls().muted);
        assert_eq!(continuity.controls().volume, 80.0);
    }

    #[test]
    fn continuity_controls_pass_through_for_apply_to_sanitize() {
        // Sanitizing (clamp finite, keep-current on non-finite,
        // mute-first ordering) is apply_controls' job (6710ef1);
        // capture/restore must not pre-clamp or drop intent.
        let mut continuity = PlaybackContinuity::default();
        continuity.capture_controls(crate::state::PlaybackControls {
            volume: 150.0,
            muted: true,
            speed: f64::NAN,
        });
        let controls = continuity.controls();
        assert_eq!(controls.volume, 150.0);
        assert!(controls.muted);
        assert!(controls.speed.is_nan());
    }
}
