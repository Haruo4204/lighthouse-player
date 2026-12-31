//! Playback progress, preferences, and failure vocabulary.
//!
//! Scope boundary: this module holds only pure domain semantics other
//! crates share — progress/resume rules, preference value types
//! (quality cap, track languages, sync offsets), and failure-layer
//! attribution. It deliberately does **not** classify streams or
//! codecs: authorized-source classification lives in `lighthouse-addon`
//! (`classify_stream` / `StreamClass`), presentation badges
//! (resolution/HDR/codec hints) in `lighthouse-metadata`, and the player
//! gate in `lighthouse-player`. A second classification vocabulary here
//! is exactly how policy leaks (see the crate-level note in
//! `lib.rs`).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::{MediaId, ValidationError, ValidationResult};

/// Fraction of the runtime whose remaining time counts as "finished"
/// (credits / outro), before the floor/ceiling below are applied. This
/// is the single source of the finished rule: [`WatchProgress`], the
/// player, and the database's continue-watching SQL (which binds these
/// constants as parameters) all derive from it — do not re-implement
/// the clamp elsewhere.
pub const FINISHED_REMAINING_FRACTION: f64 = 0.05;

/// Cap on the floor of the finished threshold, in seconds: a short
/// episode gets up to this much outro room (see
/// [`FINISHED_THRESHOLD_MIN_FRACTION`] for the proportional cap that
/// keeps the floor from swallowing a short item whole, LIB-3).
pub const FINISHED_THRESHOLD_MIN_SECS: f64 = 30.0;

/// Proportional cap on the finished-threshold floor: the floor is
/// `min(FINISHED_THRESHOLD_MIN_SECS, 10% * duration)`, so a 20 s
/// clip's threshold is 2 s (finished at 90%), not 30 s (finished
/// 1 s in), and a 2-minute short's is 12 s, not 30 s (finished at
/// 75%). At 5 minutes and up the floor is the full 30 s, so
/// ordinary episodes/films are unchanged. The database's
/// continue-watching SQL must bind this alongside the other
/// finished constants to stay in lockstep.
pub const FINISHED_THRESHOLD_MIN_FRACTION: f64 = 0.10;

/// Ceiling of the finished threshold, in seconds: a long film is not
/// "finished" with nine minutes left just because that is 5%.
pub const FINISHED_THRESHOLD_MAX_SECS: f64 = 180.0;

/// Remaining-time threshold at or below which an item counts as
/// finished:
/// `clamp(5% * duration, min(30s, 10% * duration), 180s)`.
///
/// This replaces a flat 95% rule, which is wrong at both ends (30 s of
/// credits on a 10-minute episode is the whole outro; 5% of a 3-hour
/// film is 9 minutes), and the floor itself is proportional
/// (LIB-3): a flat 30 s floor finished a 20 s clip 1 s in and a
/// 2-minute short at 75%. Boundary values: 20 s → 2 s, 2 min →
/// 12 s, 5 min → 30 s, 10 min → 30 s, 40 min → 120 s, 3 h →
/// 180 s; the threshold never exceeds 10% of the runtime. `None`
/// when the duration is unknown (non-finite or `<= 0`, e.g. live
/// channels): unknown length is never finished.
pub fn finished_threshold_secs(duration_secs: f64) -> Option<f64> {
    if !duration_secs.is_finite() || duration_secs <= 0.0 {
        return None;
    }
    let floor = FINISHED_THRESHOLD_MIN_SECS.min(FINISHED_THRESHOLD_MIN_FRACTION * duration_secs);
    Some((FINISHED_REMAINING_FRACTION * duration_secs).clamp(floor, FINISHED_THRESHOLD_MAX_SECS))
}

/// `true` when `position_secs` is within the finished threshold of
/// the end (see [`finished_threshold_secs`]). Unknown duration and
/// non-finite positions are never finished, and neither is an
/// unstarted item: without the `position_secs > 0` guard, an
/// unstarted item's remaining time equals its duration, inside
/// any threshold that covers the whole runtime. (The database's
/// continue-watching SQL already
/// requires `position_secs > 0`, so this guard cannot drift from it.)
pub fn is_finished(position_secs: f64, duration_secs: f64) -> bool {
    match finished_threshold_secs(duration_secs) {
        Some(threshold) => {
            position_secs.is_finite()
                && position_secs > 0.0
                && duration_secs - position_secs <= threshold
        }
        None => false,
    }
}

/// The one classification of a [`WatchProgress`], so continue
/// watching, library watched/unfinished filters, statistics, and
/// resume decisions stop re-deriving it from boolean combinations
/// that can disagree at the edges (unstarted short clips, unknown
/// duration, near-end positions).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressState {
    /// Never started (`position_secs == 0`), whatever the duration.
    NotStarted,
    /// Started but not finished — including unknown-duration items
    /// (live / not yet probed), which are never finished.
    InProgress,
    /// Within the finished threshold of the end
    /// (see [`finished_threshold_secs`]).
    Finished,
}

/// How far into an item playback has progressed.
///
/// Positions are fractional seconds because players report sub-second
/// positions; the database stores them as `REAL`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WatchProgress {
    /// Playback position in seconds from the start.
    pub position_secs: f64,
    /// Total runtime in seconds; `0.0` when unknown (e.g. live channels).
    pub duration_secs: f64,
}

impl WatchProgress {
    /// Creates a progress value, rejecting negative / non-finite inputs.
    /// A position past the end is clamped to the duration rather than
    /// rejected, since players occasionally overshoot on completion.
    pub fn new(position_secs: f64, duration_secs: f64) -> ValidationResult<Self> {
        let mut progress = Self {
            position_secs,
            duration_secs,
        };
        progress.check_finite_non_negative()?;
        if progress.duration_secs > 0.0 && progress.position_secs > progress.duration_secs {
            progress.position_secs = progress.duration_secs;
        }
        Ok(progress)
    }

    fn check_finite_non_negative(&self) -> ValidationResult<()> {
        for (field, value) in [
            ("position_secs", self.position_secs),
            ("duration_secs", self.duration_secs),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(ValidationError::OutOfRange {
                    field,
                    value: value.to_string(),
                });
            }
        }
        Ok(())
    }

    /// Validates the invariants [`WatchProgress::new`] enforces:
    /// both values finite and non-negative, and the position not
    /// past a known duration. Call this after deserializing
    /// untrusted input or building the struct literally, since both
    /// bypass the constructor's clamping. (`new` itself still
    /// clamps an overshooting player report instead of rejecting
    /// it; `validate` is the strict check for stored data.)
    pub fn validate(&self) -> ValidationResult<()> {
        self.check_finite_non_negative()?;
        if self.duration_secs > 0.0 && self.position_secs > self.duration_secs {
            return Err(ValidationError::OutOfRange {
                field: "position_secs",
                value: self.position_secs.to_string(),
            });
        }
        Ok(())
    }

    /// Fraction watched, clamped to `0.0..=1.0`. Returns `0.0` when the
    /// duration is unknown, so unknown-length items never look finished.
    pub fn fraction(&self) -> f64 {
        if self.duration_secs <= 0.0 {
            return 0.0;
        }
        (self.position_secs / self.duration_secs).clamp(0.0, 1.0)
    }

    /// `true` once the remaining time is within the finished
    /// threshold, `clamp(5% * duration, min(30s, 10% * duration),
    /// 180s)` (see
    /// [`finished_threshold_secs`]). Unknown duration is never
    /// finished.
    pub fn is_finished(&self) -> bool {
        is_finished(self.position_secs, self.duration_secs)
    }

    /// `true` if playback has meaningfully started but not finished —
    /// i.e. the item belongs in "continue watching". Corrupt values
    /// (struct-literal / deserialized data bypassing
    /// [`WatchProgress::new`]: non-finite or negative position, or a
    /// negative/non-finite duration — unknown is exactly `0.0`) are
    /// never in progress.
    pub fn is_in_progress(&self) -> bool {
        self.position_secs.is_finite()
            && self.position_secs > 0.0
            && self.duration_secs.is_finite()
            && self.duration_secs >= 0.0
            && !self.is_finished()
    }

    /// The single [`ProgressState`] classification of this progress.
    /// Equivalent to combining [`is_finished`](Self::is_finished)
    /// and [`is_in_progress`](Self::is_in_progress), with the
    /// unstarted case named instead of implied. Corrupt values
    /// (see [`is_in_progress`](Self::is_in_progress)) classify as
    /// `NotStarted`: they carry no resumable position.
    pub fn state(&self) -> ProgressState {
        if !self.position_secs.is_finite()
            || self.position_secs <= 0.0
            || !self.duration_secs.is_finite()
            || self.duration_secs < 0.0
        {
            ProgressState::NotStarted
        } else if self.is_finished() {
            ProgressState::Finished
        } else {
            ProgressState::InProgress
        }
    }

    /// Where playback should resume, if anywhere: the saved
    /// position for an in-progress item at or past
    /// [`MIN_RESUME_POSITION_SECS`], `None` otherwise — unstarted,
    /// barely started (stopping at 0:03 means start over), and
    /// finished items all start from the beginning, so replaying
    /// a finished title never resumes inside the credits.
    /// Unknown-duration progress resumes at its position: the
    /// duration may simply not have been probed when progress was
    /// saved, and only the caller knows whether the item is live.
    pub fn resume_position_secs(&self) -> Option<f64> {
        match self.state() {
            ProgressState::InProgress if self.position_secs >= MIN_RESUME_POSITION_SECS => {
                Some(self.position_secs)
            }
            _ => None,
        }
    }

    /// Seconds remaining, never negative. `0.0` when duration is unknown.
    pub fn remaining_secs(&self) -> f64 {
        if self.duration_secs <= 0.0 {
            return 0.0;
        }
        (self.duration_secs - self.position_secs).max(0.0)
    }
}

/// Positions below this many seconds do not resume: stopping in
/// the first seconds means starting over. Single source for the
/// resume floor; the player's load decision should derive from
/// [`WatchProgress::resume_position_secs`] rather than restating it.
pub const MIN_RESUME_POSITION_SECS: f64 = 10.0;

/// Largest accepted [`SyncOffset`] magnitude, in milliseconds
/// (60 s, matching the player subtitle-delay bound so a persisted
/// offset is never silently re-clamped on load). Generous enough
/// for wrong-release subtitle offsets (logos/recaps, SPI-08)
/// while bounding persisted garbage; audio delay uses a far
/// narrower range in the player layer.
pub const MAX_SYNC_OFFSET_MS: i32 = 60_000;

/// A subtitle or audio sync offset: how far a track is shifted
/// relative to the video. Positive delays the track (it plays
/// later), matching mpv's `sub-delay` / `audio-delay` sign
/// convention; negative advances it.
///
/// Stored as integer milliseconds so persisted values and UI steps
/// are exact. Serializes as a plain integer and rejects
/// out-of-bounds values on deserialize, so a corrupt settings blob
/// cannot resurrect an absurd offset.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(try_from = "i32", into = "i32")]
pub struct SyncOffset {
    millis: i32,
}

impl SyncOffset {
    /// No offset.
    pub const ZERO: Self = Self { millis: 0 };

    /// Creates an offset, rejecting magnitudes beyond
    /// [`MAX_SYNC_OFFSET_MS`].
    pub fn from_millis(millis: i32) -> ValidationResult<Self> {
        if millis.unsigned_abs() > MAX_SYNC_OFFSET_MS as u32 {
            return Err(ValidationError::OutOfRange {
                field: "sync_offset_ms",
                value: millis.to_string(),
            });
        }
        Ok(Self { millis })
    }

    /// Creates an offset clamped to ±[`MAX_SYNC_OFFSET_MS`] instead
    /// of rejecting — for UI steppers and engine-reported values,
    /// where saturating at the bound beats failing.
    pub fn clamped_millis(millis: i64) -> Self {
        Self {
            millis: millis.clamp(
                -i64::from(MAX_SYNC_OFFSET_MS),
                i64::from(MAX_SYNC_OFFSET_MS),
            ) as i32,
        }
    }

    /// This offset shifted by `delta_ms`, saturating at the bound.
    pub fn adjusted_by_millis(self, delta_ms: i32) -> Self {
        Self::clamped_millis(i64::from(self.millis) + i64::from(delta_ms))
    }

    /// The offset in milliseconds.
    pub fn millis(self) -> i32 {
        self.millis
    }

    /// The offset in fractional seconds, as engines (mpv
    /// `sub-delay` / `audio-delay`) take it.
    pub fn as_secs(self) -> f64 {
        f64::from(self.millis) / 1000.0
    }

    /// `true` when no shift is applied.
    pub fn is_zero(self) -> bool {
        self.millis == 0
    }
}

impl TryFrom<i32> for SyncOffset {
    type Error = ValidationError;

    fn try_from(millis: i32) -> ValidationResult<Self> {
        Self::from_millis(millis)
    }
}

impl From<SyncOffset> for i32 {
    fn from(offset: SyncOffset) -> Self {
        offset.millis
    }
}

/// Narrow exact i128 timing math to i64 by saturation, never by
/// wrapping cast (CB-8): an absurd cue time stays absurd in the
/// same direction instead of flipping sign.
fn saturate_i64(value: i128) -> i64 {
    value.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

// --- Subtitle timing: constant delay vs progressive drift ------
//
// A subtitle can be wrong in two independent ways, and the two
// corrections must never be conflated (FINISHING W1a):
//
// - **Constant delay** ([`SyncOffset`]): every cue is shifted by
//   the same amount (wrong-release logos/recaps, a fixed offset).
//   This is what a delay slider/stepper edits.
// - **Progressive drift** (rate): cues start in sync and fall
//   further out over time, classically because the subtitle was
//   authored for a different frame rate (25 fps subs on 23.976
//   video drift ~154 s per hour). No constant delay can fix this;
//   only scaling cue timestamps by a rate can.
//
// [`SubtitleTiming`] carries both as exact integers — delay in
// milliseconds, rate in micro-units (1_000_000 = x1.0) — so a
// persisted value round-trips with no float drift. Micro
// precision matters: the older milli encoding of the 25->23.976
// preset (x1.043 instead of x1.042708) is ~2.1 s wrong by the end
// of a two-hour film. Display time composes as
// `cue * rate + delay`, matching mpv's `sub-speed` + `sub-delay`.

/// Smallest accepted subtitle drift rate, in micro-units (x0.5).
/// Real fps presets live within +/-5%; the wider bound allows
/// damaged-release repair without permitting nonsense like x10.
pub const MIN_SUBTITLE_RATE_MICRO: i32 = 500_000;
/// Largest accepted subtitle drift rate, in micro-units (x2.0).
pub const MAX_SUBTITLE_RATE_MICRO: i32 = 2_000_000;
/// The identity drift rate in micro-units (x1.0, no drift).
pub const IDENTITY_SUBTITLE_RATE_MICRO: i32 = 1_000_000;

/// A subtitle timing correction: constant `delay` plus progressive
/// drift `rate`. The two are edited independently — changing the
/// delay never touches the rate and vice versa — so a delay slider
/// cannot silently destroy an fps correction (or the reverse).
///
/// Serializes as `{"delay_ms":350,"rate_micro":1042708}`; a blob
/// with only `delay_ms` (written before drift existed) loads with
/// the identity rate. Out-of-bounds values are rejected on
/// deserialize, like [`SyncOffset`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "SubtitleTimingWire", into = "SubtitleTimingWire")]
pub struct SubtitleTiming {
    delay: SyncOffset,
    rate_micro: i32,
}

#[derive(Serialize, Deserialize)]
struct SubtitleTimingWire {
    #[serde(default)]
    delay_ms: i32,
    #[serde(default = "identity_rate_micro")]
    rate_micro: i32,
}

fn identity_rate_micro() -> i32 {
    IDENTITY_SUBTITLE_RATE_MICRO
}

impl TryFrom<SubtitleTimingWire> for SubtitleTiming {
    type Error = ValidationError;

    fn try_from(wire: SubtitleTimingWire) -> ValidationResult<Self> {
        Self::new(wire.delay_ms, wire.rate_micro)
    }
}

impl From<SubtitleTiming> for SubtitleTimingWire {
    fn from(timing: SubtitleTiming) -> Self {
        Self {
            delay_ms: timing.delay_ms(),
            rate_micro: timing.rate_micro,
        }
    }
}

impl SubtitleTiming {
    /// No delay, no drift: cues show exactly as authored.
    pub const IDENTITY: Self = Self {
        delay: SyncOffset::ZERO,
        rate_micro: IDENTITY_SUBTITLE_RATE_MICRO,
    };

    /// Creates a timing, rejecting a delay beyond
    /// [`MAX_SYNC_OFFSET_MS`] or a rate outside
    /// [`MIN_SUBTITLE_RATE_MICRO`]..=[`MAX_SUBTITLE_RATE_MICRO`].
    pub fn new(delay_ms: i32, rate_micro: i32) -> ValidationResult<Self> {
        if !(MIN_SUBTITLE_RATE_MICRO..=MAX_SUBTITLE_RATE_MICRO).contains(&rate_micro) {
            return Err(ValidationError::OutOfRange {
                field: "subtitle_rate_micro",
                value: rate_micro.to_string(),
            });
        }
        Ok(Self {
            delay: SyncOffset::from_millis(delay_ms)?,
            rate_micro,
        })
    }

    /// Creates a timing clamped to the documented bounds instead
    /// of rejecting — for restoring possibly-corrupt stored rows,
    /// where saturating beats breaking playback.
    pub fn clamped(delay_ms: i64, rate_micro: i64) -> Self {
        Self {
            delay: SyncOffset::clamped_millis(delay_ms),
            rate_micro: rate_micro.clamp(
                i64::from(MIN_SUBTITLE_RATE_MICRO),
                i64::from(MAX_SUBTITLE_RATE_MICRO),
            ) as i32,
        }
    }

    /// A pure constant delay (identity rate).
    pub fn delay_only(delay_ms: i32) -> ValidationResult<Self> {
        Self::new(delay_ms, IDENTITY_SUBTITLE_RATE_MICRO)
    }

    /// A pure drift correction (zero delay) expressed as the
    /// error it removes per hour of playback: the 25->23.976 fps
    /// preset is about +153_750 ms/hour of cue scaling.
    pub fn from_drift_ms_per_hour(drift_ms_per_hour: f64) -> ValidationResult<Self> {
        if !drift_ms_per_hour.is_finite() {
            return Err(ValidationError::OutOfRange {
                field: "subtitle_drift_ms_per_hour",
                value: drift_ms_per_hour.to_string(),
            });
        }
        // rate = 1 + drift/hour; in micro-units that is
        // 1_000_000 + drift_ms * (1_000_000 / 3_600_000).
        let rate_micro = IDENTITY_SUBTITLE_RATE_MICRO as f64 + drift_ms_per_hour / 3.6;
        if rate_micro < MIN_SUBTITLE_RATE_MICRO as f64
            || rate_micro > MAX_SUBTITLE_RATE_MICRO as f64
        {
            return Err(ValidationError::OutOfRange {
                field: "subtitle_drift_ms_per_hour",
                value: drift_ms_per_hour.to_string(),
            });
        }
        Self::new(0, rate_micro.round() as i32)
    }

    /// The constant delay component.
    pub fn delay(self) -> SyncOffset {
        self.delay
    }

    /// The constant delay in milliseconds (positive = later).
    pub fn delay_ms(self) -> i32 {
        self.delay.millis()
    }

    /// The drift rate in micro-units (1_000_000 = x1.0).
    pub fn rate_micro(self) -> i32 {
        self.rate_micro
    }

    /// The drift rate as a multiplier for cue timestamps
    /// (mpv `sub-speed`).
    pub fn rate(self) -> f64 {
        f64::from(self.rate_micro) / 1_000_000.0
    }

    /// How much this rate scales cue times per hour, in
    /// milliseconds: `0` for identity, about `+153_750` for the
    /// 25->23.976 preset. This is the number that makes drift
    /// legible in a UI ("drifts ~2.6 min/hour") next to, and
    /// distinct from, the constant delay readout.
    pub fn drift_ms_per_hour(self) -> f64 {
        (self.rate() - 1.0) * 3_600_000.0
    }

    /// `true` when neither component corrects anything. Identity
    /// timings need no persisted row: restoring one is the same
    /// as restoring nothing.
    pub fn is_identity(self) -> bool {
        self == Self::IDENTITY
    }

    /// `true` when a constant delay is applied.
    pub fn has_delay(self) -> bool {
        !self.delay.is_zero()
    }

    /// `true` when a progressive-drift correction is applied.
    pub fn has_drift(self) -> bool {
        self.rate_micro != IDENTITY_SUBTITLE_RATE_MICRO
    }

    /// This timing with the delay replaced; the drift rate is
    /// preserved exactly. This is the delay-slider operation.
    pub fn with_delay_ms(self, delay_ms: i32) -> ValidationResult<Self> {
        Self::new(delay_ms, self.rate_micro)
    }

    /// This timing with the delay stepped (saturating at the
    /// bound); the drift rate is preserved exactly.
    pub fn adjusted_delay_ms(self, delta_ms: i32) -> Self {
        Self {
            delay: self.delay.adjusted_by_millis(delta_ms),
            rate_micro: self.rate_micro,
        }
    }

    /// This timing with the drift rate replaced; the constant
    /// delay is preserved exactly. This is the drift/preset
    /// operation — applying an fps preset must not reset a delay
    /// the user already dialled in.
    pub fn with_rate_micro(self, rate_micro: i32) -> ValidationResult<Self> {
        Self::new(self.delay_ms(), rate_micro)
    }

    /// This timing with an fps-mismatch preset applied to the
    /// drift rate only; the constant delay is preserved.
    pub fn with_fps_preset(self, preset: SubtitleFpsPreset) -> Self {
        Self {
            delay: self.delay,
            rate_micro: preset.rate_micro(),
        }
    }

    /// Delay reset to zero; drift preserved.
    pub fn without_delay(self) -> Self {
        Self {
            delay: SyncOffset::ZERO,
            rate_micro: self.rate_micro,
        }
    }

    /// Drift reset to identity; delay preserved.
    pub fn without_drift(self) -> Self {
        Self {
            delay: self.delay,
            rate_micro: IDENTITY_SUBTITLE_RATE_MICRO,
        }
    }

    /// Video time (ms) at which a cue authored at `cue_ms` is
    /// shown: `cue * rate + delay`, rounded to the nearest ms.
    /// Exact integer math (i128 headroom), so long films do not
    /// accumulate float error.
    pub fn display_time_ms(self, cue_ms: i64) -> i64 {
        saturate_i64(self.display_time_i128(cue_ms))
    }

    /// Exact display time before narrowing; `residual_error_ms`
    /// differences these so saturation happens once, on the
    /// final result, not on each operand (CB-8).
    fn display_time_i128(self, cue_ms: i64) -> i128 {
        let scaled = (i128::from(cue_ms) * i128::from(self.rate_micro)
            + if cue_ms >= 0 { 500_000 } else { -500_000 })
            / 1_000_000;
        scaled + i128::from(self.delay_ms())
    }

    /// Inverse of [`display_time_ms`](Self::display_time_ms):
    /// which authored cue time is on screen at video time
    /// `video_ms` (snap-to-cue / preview).
    pub fn cue_time_ms(self, video_ms: i64) -> i64 {
        let unshifted = i128::from(video_ms) - i128::from(self.delay_ms());
        let scaled = unshifted * 1_000_000;
        let rate = i128::from(self.rate_micro);
        let rounded = if scaled >= 0 {
            (scaled + rate / 2) / rate
        } else {
            (scaled - rate / 2) / rate
        };
        saturate_i64(rounded)
    }

    /// Residual error (ms) at authored time `cue_ms` if `truth`
    /// is the correction actually needed: how far off this timing
    /// still is at that point. A pure delay chosen to match at
    /// the start has a residual that grows linearly — the proof
    /// that delay cannot substitute for drift correction.
    pub fn residual_error_ms(self, truth: Self, cue_ms: i64) -> i64 {
        // Difference in i128, saturate once: subtracting two
        // i64 display times panicked in debug / wrapped in
        // release at extreme cue times (CB-8).
        saturate_i64(self.display_time_i128(cue_ms) - truth.display_time_i128(cue_ms))
    }
}

/// Frame-rate-mismatch presets: subtitles authored at one frame
/// rate played against video at another. Each preset is purely a
/// drift rate (`authored_fps / video_fps`, scaling cue
/// timestamps); it carries no delay, and applying one preserves
/// whatever constant delay is already set.
///
/// 23.976 is the exact NTSC rate 24000/1001, not the rounded
/// decimal, so the preset rate is exact to the micro-unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleFpsPreset {
    /// Authored for 25 fps, video is 23.976 fps (x1.042708).
    Fps25To23976,
    /// Authored for 23.976 fps, video is 25 fps (x0.959041).
    Fps23976To25,
    /// Authored for 24 fps, video is 23.976 fps (x1.001).
    Fps24To23976,
    /// Authored for 23.976 fps, video is 24 fps (x0.999001).
    Fps23976To24,
    /// Authored for 25 fps, video is 24 fps (x1.041667).
    Fps25To24,
    /// Authored for 24 fps, video is 25 fps (x0.96).
    Fps24To25,
}

impl SubtitleFpsPreset {
    /// Every preset, for building a picker without restating the
    /// list (and silently missing one).
    pub const ALL: [Self; 6] = [
        Self::Fps25To23976,
        Self::Fps23976To25,
        Self::Fps24To23976,
        Self::Fps23976To24,
        Self::Fps25To24,
        Self::Fps24To25,
    ];

    /// `(authored_fps, video_fps)` as exact rationals
    /// `(numerator, denominator)` pairs.
    fn fps_pair(self) -> ((i64, i64), (i64, i64)) {
        const NTSC_FILM: (i64, i64) = (24_000, 1_001); // 23.976...
        const FILM: (i64, i64) = (24, 1);
        const PAL: (i64, i64) = (25, 1);
        match self {
            Self::Fps25To23976 => (PAL, NTSC_FILM),
            Self::Fps23976To25 => (NTSC_FILM, PAL),
            Self::Fps24To23976 => (FILM, NTSC_FILM),
            Self::Fps23976To24 => (NTSC_FILM, FILM),
            Self::Fps25To24 => (PAL, FILM),
            Self::Fps24To25 => (FILM, PAL),
        }
    }

    /// The drift rate in micro-units: `authored / video`, rounded
    /// to the nearest micro-unit (error under 4 ms over 2 hours).
    pub fn rate_micro(self) -> i32 {
        let ((a_num, a_den), (v_num, v_den)) = self.fps_pair();
        // rate = (a_num/a_den) / (v_num/v_den); scale by 1e6.
        let numerator = i128::from(a_num) * i128::from(v_den) * 1_000_000;
        let denominator = i128::from(a_den) * i128::from(v_num);
        ((numerator + denominator / 2) / denominator) as i32
    }

    /// Human label naming both rates, e.g. `"25 -> 23.976 fps"`.
    /// The direction matters: the inverse preset doubles the
    /// drift instead of fixing it, so a bare multiplier is not
    /// enough.
    pub fn label(self) -> &'static str {
        match self {
            Self::Fps25To23976 => "25 -> 23.976 fps",
            Self::Fps23976To25 => "23.976 -> 25 fps",
            Self::Fps24To23976 => "24 -> 23.976 fps",
            Self::Fps23976To24 => "23.976 -> 24 fps",
            Self::Fps25To24 => "25 -> 24 fps",
            Self::Fps24To25 => "24 -> 25 fps",
        }
    }

    /// The preset whose rate matches `rate_micro` exactly, if
    /// any — so a restored timing can show which preset (if any)
    /// it came from instead of a bare multiplier.
    pub fn from_rate_micro(rate_micro: i32) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|preset| preset.rate_micro() == rate_micro)
    }
}

/// Canonicalizes a raw track/subtitle language for identity
/// purposes: parses it as a [`LanguageTag`], then maps common
/// ISO 639-2 primaries to 639-1 (`ara` -> `ar`, `eng` -> `en`),
/// preserving variant subtags (`es-419` stays `es-419`).
///
/// This is deliberately separate from [`LanguageTag`] itself,
/// whose documented contract does not map 639-1 <-> 639-2. For
/// *scoping* a persisted correction the mapping is required:
/// the same Arabic track reported as `ara` by an addon and `ar`
/// by the engine must resolve to one scope, not two.
pub fn canonical_language_tag(raw: &str) -> Option<LanguageTag> {
    let tag = LanguageTag::parse(raw).ok()?;
    let primary = match tag.primary_language() {
        "eng" => "en",
        "ara" => "ar",
        "spa" => "es",
        "fra" | "fre" => "fr",
        "deu" | "ger" => "de",
        "ita" => "it",
        "por" => "pt",
        "rus" => "ru",
        "jpn" => "ja",
        "kor" => "ko",
        "zho" | "chi" => "zh",
        "hin" => "hi",
        "tur" => "tr",
        "nld" | "dut" => "nl",
        "pol" => "pl",
        "swe" => "sv",
        "dan" => "da",
        "nor" => "no",
        "fin" => "fi",
        "fas" | "per" => "fa",
        "urd" => "ur",
        "ben" => "bn",
        "tam" => "ta",
        "tel" => "te",
        "mar" => "mr",
        "ukr" => "uk",
        "ces" | "cze" => "cs",
        "ell" | "gre" => "el",
        "heb" => "he",
        "ind" => "id",
        "msa" | "may" => "ms",
        "vie" => "vi",
        "tha" => "th",
        "aze" => "az",
        "kat" | "geo" => "ka",
        "hye" | "arm" => "hy",
        "eus" | "baq" => "eu",
        "glg" => "gl",
        "cat" => "ca",
        "hrv" => "hr",
        "srp" => "sr",
        "bul" => "bg",
        "mkd" | "mac" => "mk",
        "slk" | "slo" => "sk",
        "slv" => "sl",
        "lit" => "lt",
        "lav" => "lv",
        "est" => "et",
        "hun" => "hu",
        "ron" | "rum" => "ro",
        "isl" | "ice" => "is",
        "gle" => "ga",
        "cym" | "wel" => "cy",
        "bel" => "be",
        "pus" => "ps",
        "snd" => "sd",
        "kur" => "ku",
        other => other,
    };
    let rest = tag.as_str().split_once('-').map(|(_, rest)| rest);
    let canonical = match rest {
        Some(rest) => format!("{primary}-{rest}"),
        None => primary.to_owned(),
    };
    LanguageTag::parse(&canonical).ok()
}

/// Opaque fingerprint of the specific source/stream a subtitle
/// timing was dialled in against (one release from one addon).
///
/// Callers derive this by hashing stable source identity (addon
/// id + stream identity) — it must never be a raw stream URL:
/// URLs carry expiring tokens (a privacy leak into the database)
/// and change between sessions (the correction would never
/// restore). Validation enforces the opaque shape: 8..=128
/// chars of `[A-Za-z0-9._-]`, which a URL cannot satisfy.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SourceFingerprint(String);

impl SourceFingerprint {
    /// Creates a fingerprint, rejecting anything URL-shaped,
    /// whitespace/control-bearing, or outside 8..=128 chars.
    pub fn new(fingerprint: impl Into<String>) -> ValidationResult<Self> {
        let fingerprint = fingerprint.into();
        let valid = (8..=128).contains(&fingerprint.len())
            && fingerprint
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !valid {
            return Err(ValidationError::OutOfRange {
                field: "source_fingerprint",
                value: fingerprint,
            });
        }
        Ok(Self(fingerprint))
    }

    /// The opaque fingerprint string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SourceFingerprint {
    type Error = ValidationError;

    fn try_from(value: String) -> ValidationResult<Self> {
        Self::new(value)
    }
}

impl From<SourceFingerprint> for String {
    fn from(fingerprint: SourceFingerprint) -> Self {
        fingerprint.0
    }
}

/// Identity of one subtitle track for timing scoping: a stable
/// `track_key` plus its canonical language.
///
/// `track_key` is the external subtitle's stable id when there is
/// one, or a descriptor derived from the embedded track's
/// language/codec/title/forced/external flags (see
/// `lighthouse-player`'s track-key derivation) — never mpv's
/// per-load track id, which is meaningless next session. The
/// language is canonicalized ([`canonical_language_tag`]) so
/// `ara` and `ar` are the same scope, while variants stay
/// distinct (`es-419` is not `es`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    try_from = "SubtitleTrackIdentityWire",
    into = "SubtitleTrackIdentityWire"
)]
pub struct SubtitleTrackIdentity {
    track_key: String,
    language: Option<LanguageTag>,
}

#[derive(Serialize, Deserialize)]
struct SubtitleTrackIdentityWire {
    track_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    language: Option<String>,
}

impl TryFrom<SubtitleTrackIdentityWire> for SubtitleTrackIdentity {
    type Error = ValidationError;

    fn try_from(wire: SubtitleTrackIdentityWire) -> ValidationResult<Self> {
        Self::new(wire.track_key, wire.language.as_deref())
    }
}

impl From<SubtitleTrackIdentity> for SubtitleTrackIdentityWire {
    fn from(identity: SubtitleTrackIdentity) -> Self {
        Self {
            track_key: identity.track_key,
            language: identity.language.map(|tag| tag.as_str().to_owned()),
        }
    }
}

/// Longest accepted subtitle track key, in chars. External ids
/// and derived descriptors are short; anything longer is hostile
/// or a raw URL being smuggled into the scope.
pub const MAX_SUBTITLE_TRACK_KEY_CHARS: usize = 256;

impl SubtitleTrackIdentity {
    /// Creates an identity, canonicalizing `language` when given
    /// (an unparseable language is dropped to `None` rather than
    /// rejecting the whole identity — the track key still scopes
    /// it). The track key must be 1..=
    /// [`MAX_SUBTITLE_TRACK_KEY_CHARS`] chars with no control
    /// characters.
    pub fn new(track_key: impl Into<String>, language: Option<&str>) -> ValidationResult<Self> {
        let track_key = track_key.into();
        let trimmed = track_key.trim();
        if trimmed.is_empty()
            || trimmed.chars().count() > MAX_SUBTITLE_TRACK_KEY_CHARS
            || trimmed.chars().any(char::is_control)
        {
            return Err(ValidationError::OutOfRange {
                field: "subtitle_track_key",
                value: track_key,
            });
        }
        Ok(Self {
            track_key: trimmed.to_owned(),
            language: language.and_then(canonical_language_tag),
        })
    }

    /// The stable track key (external id or derived descriptor).
    pub fn track_key(&self) -> &str {
        &self.track_key
    }

    /// The canonical language, if the track reported a parseable
    /// one.
    pub fn language(&self) -> Option<&LanguageTag> {
        self.language.as_ref()
    }
}

/// The full scope a persisted [`SubtitleTiming`] belongs to:
/// exactly one (media identity, episode, source/stream
/// fingerprint, subtitle track/language) combination.
///
/// Every component is load-bearing. A correction dialled in for
/// one release's Arabic subtitle must not leak onto another
/// title, another episode, a different source of the same title
/// (different release timing), or a different subtitle track of
/// the same source — each of those starts from identity and
/// restores only its own stored correction.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SubtitleSyncScope {
    /// The title (requested/library media identity).
    pub media_id: MediaId,
    /// `(season, episode)` for series; `None` for movies and
    /// series-level rows.
    pub episode: Option<(u32, u32)>,
    /// The specific source/stream release.
    pub source: SourceFingerprint,
    /// The specific subtitle track and its language.
    pub subtitle: SubtitleTrackIdentity,
}

impl SubtitleSyncScope {
    /// Creates a scope, validating the media id and rejecting a
    /// zero season/episode (numbering is 1-based; `s00e00` would
    /// be a phantom scope nothing ever restores).
    pub fn new(
        media_id: MediaId,
        episode: Option<(u32, u32)>,
        source: SourceFingerprint,
        subtitle: SubtitleTrackIdentity,
    ) -> ValidationResult<Self> {
        let scope = Self {
            media_id,
            episode,
            source,
            subtitle,
        };
        scope.validate()?;
        Ok(scope)
    }

    /// Validates the invariants [`new`](Self::new) enforces, for
    /// scopes built literally or deserialized.
    pub fn validate(&self) -> ValidationResult<()> {
        self.media_id.validate()?;
        if let Some((season, episode)) = self.episode {
            if season == 0 || episode == 0 {
                return Err(ValidationError::OutOfRange {
                    field: "episode",
                    value: format!("s{season:02}e{episode:02}"),
                });
            }
        }
        Ok(())
    }

    /// Storage episode key: `''` for movie/series-level,
    /// `'s01e02'` otherwise (the database convention).
    pub fn episode_key(&self) -> String {
        match self.episode {
            Some((season, episode)) => crate::episode_key(season, episode),
            None => String::new(),
        }
    }
}

/// A user-imposed ceiling on stream resolution height.
///
/// This is a preference over the height *hint* other layers parse
/// (`lighthouse-metadata`'s `ResolvedStream::resolution`); it carries
/// no codec/HDR vocabulary, which stays with the metadata badges
/// and the player gate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityCap {
    /// No ceiling: ranking decides.
    #[default]
    Unlimited,
    /// Prefer nothing taller than this many pixels (e.g. 1080).
    MaxHeight(u16),
}

impl QualityCap {
    /// Smallest accepted cap height.
    pub const MIN_HEIGHT: u16 = 144;
    /// Largest accepted cap height (8K); taller is `Unlimited`.
    pub const MAX_HEIGHT: u16 = 4320;

    /// Creates a cap, rejecting heights outside
    /// [`MIN_HEIGHT`](Self::MIN_HEIGHT)..=[`MAX_HEIGHT`](Self::MAX_HEIGHT).
    pub fn capped_at(height: u16) -> ValidationResult<Self> {
        let cap = Self::MaxHeight(height);
        cap.validate()?;
        Ok(cap)
    }

    /// Validates a deserialized cap.
    pub fn validate(&self) -> ValidationResult<()> {
        match self {
            Self::Unlimited => Ok(()),
            Self::MaxHeight(height) if (Self::MIN_HEIGHT..=Self::MAX_HEIGHT).contains(height) => {
                Ok(())
            }
            Self::MaxHeight(height) => Err(ValidationError::OutOfRange {
                field: "quality_cap_height",
                value: height.to_string(),
            }),
        }
    }

    /// The ceiling height, or `None` when unlimited.
    pub fn max_height(self) -> Option<u16> {
        match self {
            Self::Unlimited => None,
            Self::MaxHeight(height) => Some(height),
        }
    }

    /// `true` when a stream with this height hint is within the
    /// cap. An unknown height (`None`, or a `0` hint) is always
    /// allowed: hints are presentation metadata, and absence of a
    /// label proves nothing, so the cap must never pre-filter an
    /// unlabelled stream out of existence (SPI-04).
    pub fn allows_height(self, height: Option<u16>) -> bool {
        match (self.max_height(), height) {
            (None, _) | (_, None) | (_, Some(0)) => true,
            (Some(cap), Some(height)) => height <= cap,
        }
    }
}

/// How well a candidate track language matches a [`LanguageTag`]
/// preference. Ordered so the best match compares greatest:
/// `Exact > SameLanguage > NoMatch`, for ranking candidates.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LanguageMatch {
    /// Different primary language (or an unparseable candidate).
    #[default]
    NoMatch,
    /// Same primary language, different variant (`es` vs `es-419`).
    SameLanguage,
    /// Identical tag after normalization (`es-419` vs `es-419`).
    Exact,
}

/// A normalized BCP-47-style language tag for track preferences,
/// e.g. `en`, `eng`, `es-419`, `pt-BR`, `zh-Hans`.
///
/// Normalization is case/separator only (primary lowercased,
/// region uppercased, script titlecased, `_` treated as `-`); it
/// deliberately does not map ISO 639-1 to 639-2 (`en` vs `eng`
/// is [`LanguageMatch::NoMatch`]) — that equivalence needs a
/// language table this crate does not carry, so callers that mix
/// sources (addon subtitle `lang` is usually 639-2, engine tracks
/// vary) canonicalize before comparing, or store the preference
/// in the same form the tracks report.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct LanguageTag(String);

impl LanguageTag {
    /// Parses and normalizes a tag: a 2–3 letter primary subtag,
    /// then optional 2–8 character alphanumeric subtags.
    pub fn parse(tag: &str) -> ValidationResult<Self> {
        let invalid = || ValidationError::OutOfRange {
            field: "language_tag",
            value: tag.to_owned(),
        };
        let mut subtags = tag.trim().split(['-', '_']);
        let primary = subtags.next().unwrap_or_default();
        if !(2..=3).contains(&primary.len()) || !primary.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err(invalid());
        }
        let mut normalized = primary.to_ascii_lowercase();
        for subtag in subtags {
            if !(2..=8).contains(&subtag.len())
                || !subtag.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                return Err(invalid());
            }
            normalized.push('-');
            if subtag.len() == 2 && subtag.bytes().all(|b| b.is_ascii_alphabetic()) {
                normalized.push_str(&subtag.to_ascii_uppercase());
            } else if subtag.len() == 4 && subtag.bytes().all(|b| b.is_ascii_alphabetic()) {
                let lower = subtag.to_ascii_lowercase();
                normalized.push_str(&lower[..1].to_ascii_uppercase());
                normalized.push_str(&lower[1..]);
            } else {
                normalized.push_str(&subtag.to_ascii_lowercase());
            }
        }
        Ok(Self(normalized))
    }

    /// The normalized tag, e.g. `es-419`.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The primary language subtag, e.g. `es` for `es-419`.
    pub fn primary_language(&self) -> &str {
        self.0.split('-').next().unwrap_or(&self.0)
    }

    /// Classifies a candidate track language (raw, as an addon or
    /// engine reported it) against this preference. Variant
    /// correctness is the point (SPI-08): an `es-419` preference
    /// ranks an `es-419` track `Exact` and an `es` track only
    /// `SameLanguage`, instead of a filter hiding one of them.
    pub fn match_candidate(&self, candidate: &str) -> LanguageMatch {
        match Self::parse(candidate) {
            Ok(candidate) if candidate == *self => LanguageMatch::Exact,
            Ok(candidate) if candidate.primary_language() == self.primary_language() => {
                LanguageMatch::SameLanguage
            }
            _ => LanguageMatch::NoMatch,
        }
    }
}

impl fmt::Display for LanguageTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for LanguageTag {
    type Err = ValidationError;

    fn from_str(s: &str) -> ValidationResult<Self> {
        Self::parse(s)
    }
}

impl TryFrom<String> for LanguageTag {
    type Error = ValidationError;

    fn try_from(tag: String) -> ValidationResult<Self> {
        Self::parse(&tag)
    }
}

impl From<LanguageTag> for String {
    fn from(tag: LanguageTag) -> Self {
        tag.0
    }
}

/// The user's subtitle choice. `Off` is a real, persistable
/// choice — distinct from `Automatic` — so carrying a selection
/// to the next episode (or restoring it per title) never silently
/// re-enables subtitles the user turned off (SPI-07/08).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitlePreference {
    /// No subtitles, explicitly.
    Off,
    /// Engine/addon default selection.
    #[default]
    Automatic,
    /// Prefer this language when a matching track exists.
    Preferred(LanguageTag),
}

impl SubtitlePreference {
    /// The preferred language, if one was chosen.
    pub fn preferred_language(&self) -> Option<&LanguageTag> {
        match self {
            Self::Preferred(tag) => Some(tag),
            Self::Off | Self::Automatic => None,
        }
    }

    /// `true` only for the explicit off choice.
    pub fn is_off(&self) -> bool {
        matches!(self, Self::Off)
    }
}

/// Audio + subtitle language choices as one unit, so a track
/// selection transaction (including late-arriving subtitle
/// addons) can carry and restore both without one resetting the
/// other (SPI-07). `audio: None` means engine default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TrackLanguagePreferences {
    /// Preferred audio language, if chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<LanguageTag>,
    /// Subtitle choice; defaults to automatic.
    #[serde(default)]
    pub subtitles: SubtitlePreference,
}

/// Which link in the playback chain failed: addon → stream host
/// (CDN) → network → decoder → display. Chain failures presented
/// as one opaque spinner are the ecosystem's top complaint
/// (SPI headline); naming the layer is what makes an error
/// legible and a recovery action choosable. This is attribution
/// vocabulary only — each layer's own error types stay in their
/// crates (`AddonOutcomeStatus`, `GateError`, `EngineError`, …).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackFailureLayer {
    /// The addon failed to answer, or answered unusably.
    Addon,
    /// The stream host refused/failed the media request
    /// (expired or forbidden URL, host 5xx, dead host).
    CdnHost,
    /// The local connection failed or stalled.
    Network,
    /// The engine/decoder could not decode the stream
    /// (codec/profile/bit-depth beyond it, hardware decode).
    Decoder,
    /// Decoding worked but presentation failed (HDR/Dolby Vision
    /// signalling, tone-mapping, display handshake).
    Display,
    /// Honestly unattributed; never guess a layer to blame.
    Unknown,
}

impl PlaybackFailureLayer {
    /// Plain-language name for UI attribution, e.g. "the stream
    /// host". Never carries a URL or addon-supplied string.
    pub fn label(self) -> &'static str {
        match self {
            Self::Addon => "the addon",
            Self::CdnHost => "the stream host",
            Self::Network => "your connection",
            Self::Decoder => "the decoder",
            Self::Display => "the display",
            Self::Unknown => "an unknown cause",
        }
    }

    /// The first recovery worth trying for this layer. A
    /// suggestion for the caller/UI, not a policy: retry budgets
    /// and user consent stay with the caller.
    pub fn recovery_action(self) -> RecoveryAction {
        match self {
            // Another addon may serve the same title fine.
            Self::Addon => RecoveryAction::TryAnotherAddon,
            // The URL itself is the problem; retrying it rarely
            // helps, another stream (another host) may.
            Self::CdnHost => RecoveryAction::TryAnotherStream,
            // Transient by nature: reconnect/resume the same
            // stream first (stall watchdog, SPI-03).
            Self::Network => RecoveryAction::RetrySameStream,
            // Hardware decode is the usual culprit; software
            // fallback before giving up on the stream (SPI-04).
            Self::Decoder => RecoveryAction::SoftwareDecodeFallback,
            // Prefer a stream the display chain handles (e.g.
            // SDR/HDR10-labelled over Dolby Vision).
            Self::Display => RecoveryAction::TryAnotherStream,
            Self::Unknown => RecoveryAction::RetrySameStream,
        }
    }
}

/// A suggested first recovery step for a [`PlaybackFailureLayer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    /// Reconnect/resume the same stream.
    RetrySameStream,
    /// Pick a different stream for the same title.
    TryAnotherStream,
    /// Pick a stream from a different addon.
    TryAnotherAddon,
    /// Retry with software decoding.
    SoftwareDecodeFallback,
}

/// Where a candidate fact came from, and therefore how much it
/// may be trusted. Ordered `Unknown < Hinted < Verified`.
/// The load-bearing rule: **unknown stays unknown** — a fact with
/// no source is never promoted to a guess, and a label hint is
/// never presented as verified (SPI-04: badges are the addon's
/// claim, absence proves nothing).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum FactConfidence {
    /// No source claims this fact.
    #[default]
    Unknown,
    /// Claimed by an untrusted label (stream name/title parsing).
    Hinted,
    /// Confirmed by probing the actual media/engine.
    Verified,
}

/// A fact plus its provenance. `Unknown` carries no value;
/// ranking and presentation must treat it as unknown even if a
/// deserialized value smuggles one in (see
/// [`value`](Self::value)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SourcedValue<T> {
    value: Option<T>,
    confidence: FactConfidence,
}

impl<T> Default for SourcedValue<T> {
    fn default() -> Self {
        Self::unknown()
    }
}

impl<T> SourcedValue<T> {
    /// No source claims this fact.
    pub fn unknown() -> Self {
        Self {
            value: None,
            confidence: FactConfidence::Unknown,
        }
    }

    /// Claimed by an untrusted label.
    pub fn hinted(value: T) -> Self {
        Self {
            value: Some(value),
            confidence: FactConfidence::Hinted,
        }
    }

    /// Confirmed by probing.
    pub fn verified(value: T) -> Self {
        Self {
            value: Some(value),
            confidence: FactConfidence::Verified,
        }
    }

    /// The fact, or `None` when unknown. An `Unknown` confidence
    /// suppresses any stored value, so unknown can never leak
    /// into ranking or UI as a guessed fact.
    pub fn value(&self) -> Option<&T> {
        match self.confidence {
            FactConfidence::Unknown => None,
            FactConfidence::Hinted | FactConfidence::Verified => self.value.as_ref(),
        }
    }

    /// Provenance of this fact.
    pub fn confidence(&self) -> FactConfidence {
        self.confidence
    }

    /// `true` when no source claims this fact.
    pub fn is_unknown(&self) -> bool {
        self.value().is_none()
    }
}

/// The facts ranking may consider for one playable candidate.
/// Callers (metadata/app) fill these from label hints, embedded
/// track languages, and — once probed — verified values; core
/// ranks facts, it does not parse labels or classify streams.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CandidateFacts {
    /// Resolution height with provenance; unknown by default.
    pub height: SourcedValue<u16>,
    /// Match of the candidate's known audio language against the
    /// user's preference (`NoMatch` when unknown/unset).
    pub audio_match: LanguageMatch,
    /// Match of the candidate's known subtitle language against
    /// the user's preference (`NoMatch` when unknown/unset/off).
    pub subtitle_match: LanguageMatch,
    /// Label claims a camera-copy source (CAM/HDTS/…): ranked
    /// last, mirroring metadata ranking.
    pub camera_copy: bool,
    /// Source (addon) order: earlier sources win ties, so the
    /// user's install order is respected deterministically.
    pub source_order: usize,
}

/// One explainable factor in a candidate's ranking. The
/// recommended pick carries its reasons so the UI can say *why*
/// ("1080p from the stream label, within your quality cap,
/// matches your subtitle language") instead of presenting an
/// opaque ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PickReason {
    /// Known height is within the user's quality cap.
    WithinQualityCap,
    /// Known height exceeds the cap (ranked after within-cap and
    /// unknown-height candidates, never excluded outright).
    ExceedsQualityCap,
    /// Height is labelled but unverified: the addon's claim.
    HeightFromLabel(u16),
    /// Height was probed from the actual media.
    HeightVerified(u16),
    /// No source claims a height; it was not assumed.
    HeightUnknown,
    /// Audio language matches the preference exactly.
    AudioLanguageExact,
    /// Audio language matches the preference's primary language.
    AudioLanguageSame,
    /// Subtitle language matches the preference exactly.
    SubtitleLanguageExact,
    /// Subtitle language matches the preference's primary language.
    SubtitleLanguageSame,
    /// Label claims a camera-copy source.
    CameraCopyLabel,
}

impl PickReason {
    /// Plain-language explanation for UI display.
    pub fn label(self) -> String {
        match self {
            Self::WithinQualityCap => "within your quality cap".into(),
            Self::ExceedsQualityCap => "above your quality cap".into(),
            Self::HeightFromLabel(height) => format!("{height}p from the stream label"),
            Self::HeightVerified(height) => format!("{height}p verified"),
            Self::HeightUnknown => "height unknown — not assumed".into(),
            Self::AudioLanguageExact => "matches your audio language".into(),
            Self::AudioLanguageSame => "audio in your language".into(),
            Self::SubtitleLanguageExact => "matches your subtitle language".into(),
            Self::SubtitleLanguageSame => "subtitles in your language".into(),
            Self::CameraCopyLabel => "camera-copy label".into(),
        }
    }
}

/// One candidate in ranked order: `index` into the caller's
/// candidate slice, plus the reasons that explain its factors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedCandidate {
    /// Index into the input slice passed to [`rank_candidates`].
    pub index: usize,
    /// Explainable ranking factors for this candidate.
    pub reasons: Vec<PickReason>,
}

fn candidate_reasons(facts: &CandidateFacts, cap: QualityCap) -> Vec<PickReason> {
    let mut reasons = Vec::new();
    match facts.height.value() {
        Some(&height) if height > 0 => {
            if cap.max_height().is_some() {
                reasons.push(if cap.allows_height(Some(height)) {
                    PickReason::WithinQualityCap
                } else {
                    PickReason::ExceedsQualityCap
                });
            }
            reasons.push(match facts.height.confidence() {
                FactConfidence::Verified => PickReason::HeightVerified(height),
                _ => PickReason::HeightFromLabel(height),
            });
        }
        _ => reasons.push(PickReason::HeightUnknown),
    }
    match facts.audio_match {
        LanguageMatch::Exact => reasons.push(PickReason::AudioLanguageExact),
        LanguageMatch::SameLanguage => reasons.push(PickReason::AudioLanguageSame),
        LanguageMatch::NoMatch => {}
    }
    match facts.subtitle_match {
        LanguageMatch::Exact => reasons.push(PickReason::SubtitleLanguageExact),
        LanguageMatch::SameLanguage => reasons.push(PickReason::SubtitleLanguageSame),
        LanguageMatch::NoMatch => {}
    }
    if facts.camera_copy {
        reasons.push(PickReason::CameraCopyLabel);
    }
    reasons
}

/// Ranks candidates best-first, deterministically, with reasons.
///
/// Order (mirroring metadata's label ranking, plus the user's
/// cap and language preferences): within-cap/unknown height
/// before known over-cap, camera copies last, known height
/// descending (unknown height after labelled heights for
/// determinism only — it is *not* assumed to be low quality,
/// and its reason says so), verified before hinted at equal
/// height, audio then subtitle language match, source order,
/// then input order. Same input always yields the same output;
/// no candidate is excluded, so a pick exists whenever any
/// candidate does.
pub fn rank_candidates(candidates: &[CandidateFacts], cap: QualityCap) -> Vec<RankedCandidate> {
    use std::cmp::Reverse;
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by_key(|&index| {
        let facts = &candidates[index];
        let height = facts.height.value().copied().filter(|h| *h > 0);
        (
            // Known over-cap heights rank after everything else.
            !cap.allows_height(height),
            facts.camera_copy,
            Reverse(height.unwrap_or(0)),
            Reverse(facts.height.confidence()),
            Reverse(facts.audio_match),
            Reverse(facts.subtitle_match),
            facts.source_order,
            index,
        )
    });
    order
        .into_iter()
        .map(|index| RankedCandidate {
            index,
            reasons: candidate_reasons(&candidates[index], cap),
        })
        .collect()
}

/// The one recommended pick: the best-ranked candidate with its
/// reasons, or `None` when there are no candidates. This is a
/// recommendation, not a filter — the full ranked list remains
/// available via [`rank_candidates`].
pub fn recommended_pick(candidates: &[CandidateFacts], cap: QualityCap) -> Option<RankedCandidate> {
    rank_candidates(candidates, cap).into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fraction_and_finished_threshold() {
        let halfway = WatchProgress::new(1800.0, 3600.0).unwrap();
        assert_eq!(halfway.fraction(), 0.5);
        assert!(!halfway.is_finished());
        assert!(halfway.is_in_progress());
        assert_eq!(halfway.remaining_secs(), 1800.0);

        // 1 h: 5% = 180 s, exactly at the ceiling.
        let credits = WatchProgress::new(3420.0, 3600.0).unwrap();
        assert!(credits.is_finished());
        assert!(!credits.is_in_progress());

        let just_under = WatchProgress::new(3419.9, 3600.0).unwrap();
        assert!(!just_under.is_finished());
    }

    #[test]
    fn finished_clamp_boundaries() {
        // 10 min: 5% = 30 s, at the floor.
        assert_eq!(finished_threshold_secs(600.0), Some(30.0));
        assert!(!is_finished(569.9, 600.0));
        assert!(is_finished(570.0, 600.0));
        // 40 min: 5% = 120 s, inside the clamp.
        assert_eq!(finished_threshold_secs(2400.0), Some(120.0));
        assert!(!is_finished(2279.9, 2400.0));
        assert!(is_finished(2280.0, 2400.0));
        // 3 h: 5% = 540 s, clamped to the 180 s ceiling — 96.7%
        // watched (360 s left) is NOT finished, unlike flat 95%.
        assert_eq!(finished_threshold_secs(10800.0), Some(180.0));
        assert!(!is_finished(10440.0, 10800.0));
        assert!(!is_finished(10619.9, 10800.0));
        assert!(is_finished(10620.0, 10800.0));
        // Short item: the 30 s floor beats 5% — 90% of 5 min watched
        // (30 s left) IS finished, unlike flat 95%.
        assert_eq!(finished_threshold_secs(300.0), Some(30.0));
        assert!(!is_finished(269.9, 300.0));
        assert!(is_finished(270.0, 300.0));
        // WatchProgress delegates to the same rule.
        assert!(WatchProgress::new(270.0, 300.0).unwrap().is_finished());
        assert!(!WatchProgress::new(10440.0, 10800.0).unwrap().is_finished());
        // Unknown / bad durations and positions are never finished.
        assert_eq!(finished_threshold_secs(0.0), None);
        assert_eq!(finished_threshold_secs(-60.0), None);
        assert_eq!(finished_threshold_secs(f64::NAN), None);
        assert_eq!(finished_threshold_secs(f64::INFINITY), None);
        assert!(!is_finished(100.0, 0.0));
        assert!(!is_finished(f64::NAN, 3600.0));
    }

    #[test]
    fn finished_floor_is_proportional_for_shorts() {
        // LIB-3: the 30 s floor must shrink with the item, or a
        // 20 s clip is "finished" 1 s in and a 2-minute short at
        // 75%. Floor is min(30 s, 10% of duration), so shorts are
        // finished at 90% and >= 5 min items are unchanged.
        assert_eq!(finished_threshold_secs(20.0), Some(2.0));
        assert_eq!(finished_threshold_secs(60.0), Some(6.0));
        assert_eq!(finished_threshold_secs(120.0), Some(12.0));
        assert_eq!(finished_threshold_secs(240.0), Some(24.0));
        assert_eq!(finished_threshold_secs(300.0), Some(30.0));
        assert!(!is_finished(1.0, 20.0));
        assert!(!is_finished(1.0, 31.0));
        assert!(!is_finished(10.0, 20.0));
        assert!(!is_finished(17.9, 20.0));
        assert!(is_finished(18.0, 20.0));
        assert!(!is_finished(30.0, 60.0));
        assert!(!is_finished(90.0, 120.0));
        assert!(is_finished(108.0, 120.0));
        // A started short is in progress (continue watching), not
        // finished/watched.
        let short = WatchProgress::new(1.0, 20.0).unwrap();
        assert!(short.is_in_progress());
        assert_eq!(short.state(), ProgressState::InProgress);
        // Invariant at every length: the threshold never exceeds
        // 10% of the runtime.
        for duration in [1.0, 20.0, 60.0, 120.0, 300.0, 600.0, 2_400.0, 10_800.0] {
            let threshold = finished_threshold_secs(duration).unwrap();
            assert!(
                threshold <= duration * 0.10,
                "{threshold} > 10% of {duration}"
            );
        }
    }

    #[test]
    fn unknown_duration_never_finished() {
        let live = WatchProgress::new(600.0, 0.0).unwrap();
        assert_eq!(live.fraction(), 0.0);
        assert!(!live.is_finished());
        assert_eq!(live.remaining_secs(), 0.0);
    }

    #[test]
    fn position_clamped_and_bad_values_rejected() {
        let overshoot = WatchProgress::new(3700.0, 3600.0).unwrap();
        assert_eq!(overshoot.position_secs, 3600.0);
        assert_eq!(overshoot.fraction(), 1.0);

        assert!(WatchProgress::new(-1.0, 3600.0).is_err());
        assert!(WatchProgress::new(0.0, f64::NAN).is_err());
        assert!(WatchProgress::new(f64::INFINITY, 3600.0).is_err());
    }

    #[test]
    fn not_started_is_not_in_progress() {
        let fresh = WatchProgress::new(0.0, 3600.0).unwrap();
        assert!(!fresh.is_in_progress());
        assert!(!fresh.is_finished());
    }

    #[test]
    fn progress_state_and_resume_position() {
        // Unstarted short clip: the 30 s threshold floor must not
        // mark it finished before anyone pressed play.
        let short_fresh = WatchProgress::new(0.0, 20.0).unwrap();
        assert_eq!(short_fresh.state(), ProgressState::NotStarted);
        assert!(!short_fresh.is_finished());
        assert!(!is_finished(0.0, 20.0));
        assert_eq!(short_fresh.resume_position_secs(), None);

        let midway = WatchProgress::new(1800.0, 3600.0).unwrap();
        assert_eq!(midway.state(), ProgressState::InProgress);
        assert_eq!(midway.resume_position_secs(), Some(1800.0));

        // Finished (credits): replay starts over, never resumes
        // inside the outro.
        let credits = WatchProgress::new(3500.0, 3600.0).unwrap();
        assert_eq!(credits.state(), ProgressState::Finished);
        assert_eq!(credits.resume_position_secs(), None);

        // Unknown duration: started, never finished, resumes.
        let unprobed = WatchProgress::new(600.0, 0.0).unwrap();
        assert_eq!(unprobed.state(), ProgressState::InProgress);
        assert_eq!(unprobed.resume_position_secs(), Some(600.0));
        let unprobed_fresh = WatchProgress::new(0.0, 0.0).unwrap();
        assert_eq!(unprobed_fresh.state(), ProgressState::NotStarted);

        // Episode completion is the same classification on the
        // episode's own progress (40 min episode, 100 s left).
        let episode_done = WatchProgress::new(2300.0, 2400.0).unwrap();
        assert_eq!(episode_done.state(), ProgressState::Finished);

        // Barely started: in progress, but resume starts over.
        let barely = WatchProgress::new(3.0, 3600.0).unwrap();
        assert_eq!(barely.state(), ProgressState::InProgress);
        assert_eq!(barely.resume_position_secs(), None);
        let at_floor = WatchProgress::new(MIN_RESUME_POSITION_SECS, 3600.0).unwrap();
        assert_eq!(
            at_floor.resume_position_secs(),
            Some(MIN_RESUME_POSITION_SECS)
        );
    }

    #[test]
    fn corrupt_progress_never_resumes_or_counts_in_progress() {
        // Struct literals bypass WatchProgress::new (deserialized /
        // corrupt stored rows): a negative or non-finite duration is
        // corrupt, not "unknown" (unknown is exactly 0), so it must
        // not resume at an unverifiable position — matching
        // lighthouse-player's resume_decision.
        for (position_secs, duration_secs) in [
            (1200.0, -1.0),
            (1200.0, f64::NAN),
            (1200.0, f64::INFINITY),
            (f64::NAN, 3600.0),
            (f64::INFINITY, f64::INFINITY),
            (-5.0, 3600.0),
        ] {
            let corrupt = WatchProgress {
                position_secs,
                duration_secs,
            };
            assert_eq!(corrupt.resume_position_secs(), None, "{corrupt:?}");
            assert!(!corrupt.is_in_progress(), "{corrupt:?}");
            assert_eq!(corrupt.state(), ProgressState::NotStarted, "{corrupt:?}");
        }
        // Exact resume: an in-progress position returns verbatim.
        let exact = WatchProgress::new(1234.567, 3600.0).unwrap();
        assert_eq!(exact.resume_position_secs(), Some(1234.567));
    }

    #[test]
    fn validate_rejects_overshoot_that_new_clamps() {
        // Struct-literal / deserialized data bypasses the clamp;
        // validate is the strict check for stored values.
        let stored = WatchProgress {
            position_secs: 3700.0,
            duration_secs: 3600.0,
        };
        assert!(stored.validate().is_err());
        // Unknown duration has nothing to overshoot.
        let live = WatchProgress {
            position_secs: 3700.0,
            duration_secs: 0.0,
        };
        assert!(live.validate().is_ok());
        // The constructor still clamps player overshoot.
        assert_eq!(
            WatchProgress::new(3700.0, 3600.0).unwrap().position_secs,
            3600.0
        );
    }

    #[test]
    fn sync_offset_bounds_steps_and_serde() {
        assert_eq!(SyncOffset::ZERO.millis(), 0);
        assert!(SyncOffset::default().is_zero());
        assert_eq!(SyncOffset::from_millis(-1500).unwrap().as_secs(), -1.5);
        assert!(SyncOffset::from_millis(MAX_SYNC_OFFSET_MS).is_ok());
        assert!(SyncOffset::from_millis(-MAX_SYNC_OFFSET_MS).is_ok());
        assert!(SyncOffset::from_millis(MAX_SYNC_OFFSET_MS + 1).is_err());
        assert!(SyncOffset::from_millis(i32::MIN).is_err());

        // Steppers saturate instead of wrapping or failing.
        let near_max = SyncOffset::from_millis(MAX_SYNC_OFFSET_MS - 100).unwrap();
        assert_eq!(
            near_max.adjusted_by_millis(500).millis(),
            MAX_SYNC_OFFSET_MS
        );
        assert_eq!(
            SyncOffset::clamped_millis(i64::MIN).millis(),
            -MAX_SYNC_OFFSET_MS
        );

        // Plain-integer serde; out-of-bounds blobs are rejected.
        let offset = SyncOffset::from_millis(250).unwrap();
        assert_eq!(serde_json::to_string(&offset).unwrap(), "250");
        assert_eq!(serde_json::from_str::<SyncOffset>("250").unwrap(), offset);
        assert!(serde_json::from_str::<SyncOffset>("999999999").is_err());
    }

    #[test]
    fn quality_cap_allows_unknown_height() {
        let cap = QualityCap::capped_at(1080).unwrap();
        assert_eq!(cap.max_height(), Some(1080));
        assert!(cap.allows_height(Some(720)));
        assert!(cap.allows_height(Some(1080)));
        assert!(!cap.allows_height(Some(2160)));
        // Unlabelled streams are never pre-filtered (SPI-04).
        assert!(cap.allows_height(None));
        assert!(cap.allows_height(Some(0)));

        assert_eq!(QualityCap::default(), QualityCap::Unlimited);
        assert!(QualityCap::Unlimited.allows_height(Some(4320)));
        assert!(QualityCap::capped_at(QualityCap::MIN_HEIGHT - 1).is_err());
        assert!(QualityCap::capped_at(QualityCap::MAX_HEIGHT + 1).is_err());
        // Deserialized caps validate too.
        assert!(QualityCap::MaxHeight(0).validate().is_err());
        assert!(QualityCap::MaxHeight(720).validate().is_ok());
    }

    #[test]
    fn language_tag_normalization_and_variant_matching() {
        assert_eq!(LanguageTag::parse(" ES_419 ").unwrap().as_str(), "es-419");
        assert_eq!(LanguageTag::parse("pt-br").unwrap().as_str(), "pt-BR");
        assert_eq!(LanguageTag::parse("zh-hans").unwrap().as_str(), "zh-Hans");
        assert_eq!(LanguageTag::parse("ENG").unwrap().as_str(), "eng");
        assert_eq!(
            LanguageTag::parse("es-419").unwrap().primary_language(),
            "es"
        );

        let pref = LanguageTag::parse("es-419").unwrap();
        assert_eq!(pref.match_candidate("es-419"), LanguageMatch::Exact);
        assert_eq!(pref.match_candidate("ES_419"), LanguageMatch::Exact);
        assert_eq!(pref.match_candidate("es"), LanguageMatch::SameLanguage);
        assert_eq!(pref.match_candidate("es-ES"), LanguageMatch::SameLanguage);
        assert_eq!(pref.match_candidate("pt-BR"), LanguageMatch::NoMatch);
        assert_eq!(
            pref.match_candidate("undetermined!"),
            LanguageMatch::NoMatch
        );
        // No ISO 639-1 <-> 639-2 table in core (documented).
        let english = LanguageTag::parse("en").unwrap();
        assert_eq!(english.match_candidate("eng"), LanguageMatch::NoMatch);
        // Ranking order: exact beats same-language beats none.
        assert!(LanguageMatch::Exact > LanguageMatch::SameLanguage);
        assert!(LanguageMatch::SameLanguage > LanguageMatch::NoMatch);

        for bad in ["", "e", "english", "en-", "en-!", "123", "en-123456789"] {
            assert!(LanguageTag::parse(bad).is_err(), "{bad:?}");
        }
        // Serde round-trips normalized and rejects invalid tags.
        let json = serde_json::to_string(&pref).unwrap();
        assert_eq!(json, "\"es-419\"");
        assert_eq!(serde_json::from_str::<LanguageTag>(&json).unwrap(), pref);
        assert!(serde_json::from_str::<LanguageTag>("\"english\"").is_err());
    }

    #[test]
    fn track_language_preferences_keep_subtitle_off_distinct() {
        let prefs = TrackLanguagePreferences {
            audio: Some(LanguageTag::parse("ja").unwrap()),
            subtitles: SubtitlePreference::Off,
        };
        assert!(prefs.subtitles.is_off());
        assert_eq!(prefs.subtitles.preferred_language(), None);

        let json = serde_json::to_string(&prefs).unwrap();
        let back: TrackLanguagePreferences = serde_json::from_str(&json).unwrap();
        assert_eq!(back, prefs);
        // Off survives persistence as off, not as automatic.
        assert_ne!(back.subtitles, SubtitlePreference::Automatic);

        // Empty/older blobs default to engine choice everywhere.
        let defaults: TrackLanguagePreferences = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults, TrackLanguagePreferences::default());
        assert_eq!(defaults.subtitles, SubtitlePreference::Automatic);

        let preferred = SubtitlePreference::Preferred(LanguageTag::parse("en").unwrap());
        assert_eq!(
            preferred.preferred_language().map(LanguageTag::as_str),
            Some("en")
        );
        assert!(!preferred.is_off());
    }

    #[test]
    fn failure_layer_attribution_and_recovery() {
        use PlaybackFailureLayer as Layer;
        assert_eq!(
            Layer::Addon.recovery_action(),
            RecoveryAction::TryAnotherAddon
        );
        assert_eq!(
            Layer::CdnHost.recovery_action(),
            RecoveryAction::TryAnotherStream
        );
        assert_eq!(
            Layer::Network.recovery_action(),
            RecoveryAction::RetrySameStream
        );
        assert_eq!(
            Layer::Decoder.recovery_action(),
            RecoveryAction::SoftwareDecodeFallback
        );
        assert_eq!(
            Layer::Display.recovery_action(),
            RecoveryAction::TryAnotherStream
        );
        assert_eq!(
            Layer::Unknown.recovery_action(),
            RecoveryAction::RetrySameStream
        );

        // Labels are plain language and distinct per layer.
        let layers = [
            Layer::Addon,
            Layer::CdnHost,
            Layer::Network,
            Layer::Decoder,
            Layer::Display,
            Layer::Unknown,
        ];
        let mut labels: Vec<&str> = layers.iter().map(|layer| layer.label()).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), layers.len());

        // Stable serde names for logs/persistence.
        assert_eq!(
            serde_json::to_string(&Layer::CdnHost).unwrap(),
            "\"cdn_host\""
        );
        assert_eq!(
            serde_json::from_str::<PlaybackFailureLayer>("\"decoder\"").unwrap(),
            Layer::Decoder
        );
    }

    #[test]
    fn sourced_value_unknown_stays_unknown() {
        let unknown: SourcedValue<u16> = SourcedValue::unknown();
        assert_eq!(unknown.value(), None);
        assert!(unknown.is_unknown());
        assert_eq!(SourcedValue::<u16>::default(), unknown);

        let hinted = SourcedValue::hinted(1080);
        assert_eq!(hinted.value(), Some(&1080));
        assert_eq!(hinted.confidence(), FactConfidence::Hinted);
        assert!(FactConfidence::Verified > FactConfidence::Hinted);
        assert!(FactConfidence::Hinted > FactConfidence::Unknown);

        // A deserialized unknown carrying a smuggled value still
        // reads as unknown everywhere.
        let smuggled: SourcedValue<u16> =
            serde_json::from_str(r#"{"value":2160,"confidence":"unknown"}"#).unwrap();
        assert_eq!(smuggled.value(), None);
        assert!(smuggled.is_unknown());
    }

    #[test]
    fn ranking_is_deterministic_explainable_and_cap_aware() {
        let cap = QualityCap::capped_at(1080).unwrap();
        let candidates = vec![
            // 0: over cap.
            CandidateFacts {
                height: SourcedValue::hinted(2160),
                ..Default::default()
            },
            // 1: within cap, subtitle match.
            CandidateFacts {
                height: SourcedValue::hinted(1080),
                subtitle_match: LanguageMatch::Exact,
                source_order: 1,
                ..Default::default()
            },
            // 2: unknown height — not assumed, not excluded.
            CandidateFacts {
                source_order: 0,
                ..Default::default()
            },
            // 3: camera copy at cap height.
            CandidateFacts {
                height: SourcedValue::hinted(1080),
                camera_copy: true,
                ..Default::default()
            },
            // 4: verified 1080, earlier source than 1.
            CandidateFacts {
                height: SourcedValue::verified(1080),
                source_order: 0,
                ..Default::default()
            },
        ];
        let ranked = rank_candidates(&candidates, cap);
        let order: Vec<usize> = ranked.iter().map(|r| r.index).collect();
        // Verified 1080 > hinted 1080 > unknown > camera copy >
        // known over-cap. Deterministic across runs.
        assert_eq!(order, [4, 1, 2, 3, 0]);
        assert_eq!(rank_candidates(&candidates, cap), ranked);

        let pick = recommended_pick(&candidates, cap).unwrap();
        assert_eq!(pick.index, 4);
        assert!(pick.reasons.contains(&PickReason::WithinQualityCap));
        assert!(pick.reasons.contains(&PickReason::HeightVerified(1080)));
        let labels: Vec<String> = pick.reasons.iter().map(|r| r.label()).collect();
        assert!(labels.iter().any(|l| l.contains("verified")), "{labels:?}");

        // Unknown height explains itself as unknown, never as a
        // guessed resolution; over-cap is demoted, not excluded.
        let unknown = ranked.iter().find(|r| r.index == 2).unwrap();
        assert_eq!(unknown.reasons, [PickReason::HeightUnknown]);
        let over_cap = ranked.iter().find(|r| r.index == 0).unwrap();
        assert!(over_cap.reasons.contains(&PickReason::ExceedsQualityCap));
        assert!(over_cap
            .reasons
            .contains(&PickReason::HeightFromLabel(2160)));

        // No candidates, no pick; unlimited cap has no cap reason.
        assert_eq!(recommended_pick(&[], cap), None);
        let uncapped = recommended_pick(&candidates, QualityCap::Unlimited).unwrap();
        assert_eq!(uncapped.index, 0);
        assert!(!uncapped.reasons.contains(&PickReason::WithinQualityCap));
    }

    #[test]
    fn subtitle_timing_delay_and_drift_are_independent() {
        // Delay slider operation: rate preserved exactly.
        let preset = SubtitleTiming::IDENTITY.with_fps_preset(SubtitleFpsPreset::Fps25To23976);
        assert_eq!(preset.rate_micro(), 1_042_708);
        let delayed = preset.with_delay_ms(350).unwrap();
        assert_eq!(delayed.delay_ms(), 350);
        assert_eq!(delayed.rate_micro(), preset.rate_micro());
        assert_eq!(delayed.adjusted_delay_ms(-50).delay_ms(), 300);
        assert_eq!(
            delayed.adjusted_delay_ms(-50).rate_micro(),
            preset.rate_micro()
        );

        // Drift/preset operation: delay preserved exactly.
        let redrifted = delayed.with_fps_preset(SubtitleFpsPreset::Fps23976To25);
        assert_eq!(redrifted.delay_ms(), 350);
        assert_eq!(redrifted.rate_micro(), 959_041);

        // Separate resets: each clears only its own component.
        assert_eq!(delayed.without_delay().delay_ms(), 0);
        assert!(delayed.without_delay().has_drift());
        assert_eq!(
            delayed.without_drift().rate_micro(),
            IDENTITY_SUBTITLE_RATE_MICRO
        );
        assert!(delayed.without_drift().has_delay());
        assert!(SubtitleTiming::IDENTITY.is_identity());
        assert!(!delayed.is_identity());

        // Bounds rejected, clamped constructor saturates.
        assert!(SubtitleTiming::new(MAX_SYNC_OFFSET_MS + 1, IDENTITY_SUBTITLE_RATE_MICRO).is_err());
        assert!(SubtitleTiming::new(0, MIN_SUBTITLE_RATE_MICRO - 1).is_err());
        assert!(SubtitleTiming::new(0, MAX_SUBTITLE_RATE_MICRO + 1).is_err());
        let clamped = SubtitleTiming::clamped(i64::MAX, i64::MIN);
        assert_eq!(clamped.delay_ms(), MAX_SYNC_OFFSET_MS);
        assert_eq!(clamped.rate_micro(), MIN_SUBTITLE_RATE_MICRO);
    }

    #[test]
    fn subtitle_timing_drift_math_and_preset_exactness() {
        // Every preset rate is the exact authored/video ratio.
        let expected = [
            (SubtitleFpsPreset::Fps25To23976, 1_042_708),
            (SubtitleFpsPreset::Fps23976To25, 959_041),
            (SubtitleFpsPreset::Fps24To23976, 1_001_000),
            (SubtitleFpsPreset::Fps23976To24, 999_001),
            (SubtitleFpsPreset::Fps25To24, 1_041_667),
            (SubtitleFpsPreset::Fps24To25, 960_000),
        ];
        for (preset, rate_micro) in expected {
            assert_eq!(preset.rate_micro(), rate_micro, "{}", preset.label());
            assert_eq!(SubtitleFpsPreset::from_rate_micro(rate_micro), Some(preset));
        }
        assert_eq!(
            SubtitleFpsPreset::from_rate_micro(IDENTITY_SUBTITLE_RATE_MICRO),
            None
        );

        // 25 fps subs on 23.976 video, 2 h film: uncorrected cues
        // are ~5 min early at the end; the preset leaves <10 ms.
        // A pure delay matched at the start cannot fix this: its
        // residual grows linearly to the same ~5 min.
        let truth = SubtitleTiming::IDENTITY.with_fps_preset(SubtitleFpsPreset::Fps25To23976);
        let end_ms = 7_200_000;
        assert!(
            SubtitleTiming::IDENTITY
                .residual_error_ms(truth, end_ms)
                .abs()
                > 300_000
        );
        assert_eq!(truth.residual_error_ms(truth, end_ms), 0);
        let delay_only = SubtitleTiming::delay_only(0).unwrap();
        assert_eq!(delay_only.residual_error_ms(truth, 0), 0);
        assert!(delay_only.residual_error_ms(truth, end_ms).abs() > 300_000);

        // Display/cue times compose and invert (delay + drift).
        let timing = truth.with_delay_ms(350).unwrap();
        assert_eq!(timing.display_time_ms(0), 350);
        assert!((timing.cue_time_ms(timing.display_time_ms(3_600_000)) - 3_600_000).abs() <= 1);
        assert!((timing.drift_ms_per_hour() - 153_748.8).abs() < 1.0);

        // Drift-per-hour construction round-trips the preset.
        let from_drift = SubtitleTiming::from_drift_ms_per_hour(truth.drift_ms_per_hour()).unwrap();
        assert_eq!(from_drift.rate_micro(), truth.rate_micro());
        assert!(SubtitleTiming::from_drift_ms_per_hour(f64::NAN).is_err());
        assert!(SubtitleTiming::from_drift_ms_per_hour(1e12).is_err());
    }

    #[test]
    fn subtitle_timing_serde_exact_and_back_compatible() {
        let timing = SubtitleTiming::new(350, 1_042_708).unwrap();
        let json = serde_json::to_string(&timing).unwrap();
        assert_eq!(json, r#"{"delay_ms":350,"rate_micro":1042708}"#);
        assert_eq!(
            serde_json::from_str::<SubtitleTiming>(&json).unwrap(),
            timing
        );
        // Pre-drift blob: delay only, identity rate.
        let old: SubtitleTiming = serde_json::from_str(r#"{"delay_ms":-250}"#).unwrap();
        assert_eq!(old, SubtitleTiming::delay_only(-250).unwrap());
        // Corrupt blobs rejected, not resurrected.
        assert!(serde_json::from_str::<SubtitleTiming>(r#"{"delay_ms":99999999}"#).is_err());
        assert!(serde_json::from_str::<SubtitleTiming>(r#"{"rate_micro":10}"#).is_err());
    }

    #[test]
    fn subtitle_timing_extreme_cue_times_saturate_instead_of_wrapping() {
        // CB-8: i128 headroom makes the product exact, but the
        // narrowing cast wrapped (release) and the residual
        // subtraction panicked (debug) at cue_ms = i64::MAX/2.
        let double = SubtitleTiming::new(0, MAX_SUBTITLE_RATE_MICRO).unwrap();
        let half = SubtitleTiming::new(0, MIN_SUBTITLE_RATE_MICRO).unwrap();
        assert_eq!(double.display_time_ms(i64::MAX / 2), i64::MAX - 1);
        assert_eq!(double.display_time_ms(i64::MAX), i64::MAX);
        assert_eq!(double.display_time_ms(i64::MIN), i64::MIN);
        assert_eq!(half.cue_time_ms(i64::MAX), i64::MAX);
        assert_eq!(half.cue_time_ms(i64::MIN), i64::MIN);
        // Residual stays exact where it fits, saturates where the
        // true difference exceeds i64 (not merely the difference
        // of two already-saturated display times).
        assert_eq!(
            SubtitleTiming::IDENTITY.residual_error_ms(double, i64::MAX / 2),
            -(i64::MAX / 2)
        );
        assert_eq!(double.residual_error_ms(half, i64::MAX), i64::MAX);
        assert_eq!(half.residual_error_ms(double, i64::MAX), i64::MIN);
    }

    #[test]
    fn subtitle_sync_scope_identity_and_canonical_language() {
        // ara/ar and eng/en are one scope; variants stay distinct.
        assert_eq!(canonical_language_tag("ara").unwrap().as_str(), "ar");
        assert_eq!(canonical_language_tag("AR").unwrap().as_str(), "ar");
        assert_eq!(canonical_language_tag("eng").unwrap().as_str(), "en");
        assert_eq!(canonical_language_tag("es-419").unwrap().as_str(), "es-419");
        assert_eq!(
            canonical_language_tag("spa-419").unwrap().as_str(),
            "es-419"
        );
        assert!(canonical_language_tag("not a lang!").is_none());

        let scope = |media: &str, episode, source: &str, key: &str, lang: Option<&str>| {
            SubtitleSyncScope::new(
                MediaId::parse(media).unwrap(),
                episode,
                SourceFingerprint::new(source).unwrap(),
                SubtitleTrackIdentity::new(key, lang).unwrap(),
            )
            .unwrap()
        };
        let base = scope("imdb:tt0133093", None, "src-aaaa1111", "sub-1", Some("ara"));
        // Same scope via the other language spelling.
        assert_eq!(
            base,
            scope("imdb:tt0133093", None, "src-aaaa1111", "sub-1", Some("ar"))
        );
        assert_eq!(base.episode_key(), "");
        // Every component distinguishes the scope (no leak).
        assert_ne!(
            base,
            scope("imdb:tt0903747", None, "src-aaaa1111", "sub-1", Some("ar"))
        );
        assert_ne!(
            base,
            scope(
                "imdb:tt0133093",
                Some((1, 1)),
                "src-aaaa1111",
                "sub-1",
                Some("ar")
            )
        );
        assert_ne!(
            base,
            scope("imdb:tt0133093", None, "src-bbbb2222", "sub-1", Some("ar"))
        );
        assert_ne!(
            base,
            scope("imdb:tt0133093", None, "src-aaaa1111", "sub-2", Some("ar"))
        );
        assert_ne!(
            base,
            scope("imdb:tt0133093", None, "src-aaaa1111", "sub-1", Some("en"))
        );
        assert_eq!(
            scope(
                "imdb:tt0903747",
                Some((1, 2)),
                "src-aaaa1111",
                "sub-1",
                Some("en")
            )
            .episode_key(),
            "s01e02"
        );

        // Raw URLs / tokens can never be a source fingerprint.
        for bad in [
            "https://cdn.example.org/a.mkv?token=x",
            "short",
            "has space in it",
            "",
        ] {
            assert!(SourceFingerprint::new(bad).is_err(), "{bad:?}");
        }
        // Zero episode numbering and empty/control track keys rejected.
        assert!(SubtitleSyncScope::new(
            MediaId::imdb("tt0133093").unwrap(),
            Some((0, 1)),
            SourceFingerprint::new("src-aaaa1111").unwrap(),
            SubtitleTrackIdentity::new("sub-1", Some("ar")).unwrap(),
        )
        .is_err());
        assert!(SubtitleTrackIdentity::new("  ", Some("ar")).is_err());
        assert!(SubtitleTrackIdentity::new("bad\u{7}key", Some("ar")).is_err());
        // Unparseable language drops to None; the key still scopes.
        assert_eq!(
            SubtitleTrackIdentity::new("sub-1", Some("!!"))
                .unwrap()
                .language(),
            None
        );

        // Scope serde round-trips (language already canonical).
        let json = serde_json::to_string(&base).unwrap();
        assert_eq!(
            serde_json::from_str::<SubtitleSyncScope>(&json).unwrap(),
            base
        );
    }

    #[test]
    fn ranking_language_and_source_order_break_ties() {
        let base = CandidateFacts {
            height: SourcedValue::hinted(720),
            ..Default::default()
        };
        let candidates = vec![
            CandidateFacts {
                source_order: 0,
                ..base
            },
            CandidateFacts {
                audio_match: LanguageMatch::SameLanguage,
                source_order: 1,
                ..base
            },
            CandidateFacts {
                audio_match: LanguageMatch::Exact,
                source_order: 2,
                ..base
            },
        ];
        let order: Vec<usize> = rank_candidates(&candidates, QualityCap::Unlimited)
            .iter()
            .map(|r| r.index)
            .collect();
        assert_eq!(order, [2, 1, 0]);
    }
}
