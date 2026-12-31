//! Audio/subtitle sync offset logic (SPI-08, swarm 03 §7, 04 §10).
//!
//! Subtitles need *both* a constant delay and a speed (fps-ratio)
//! correction: delay alone cannot fix progressive drift, speed
//! alone cannot fix a constant offset. Audio delay is a separate
//! control with its own bounds and sign wording — the two must
//! never be conflated. All values are validated/clamped here so
//! no caller can push an absurd offset into mpv, and the structs
//! are persistence-ready plain data (per title+subtitle identity
//! for subtitles; device+global+title scopes summed for audio).
//!
//! The canonical persisted form is `lighthouse_core::SubtitleTiming`
//! (integer delay_ms + rate_micro) scoped by
//! `lighthouse_core::SubtitleSyncScope`; [`SubtitleSync`] is the
//! player's float working form and converts losslessly to/from
//! it. Delay and drift are separate controls throughout: the
//! delay slider/steppers never touch the drift rate, and fps
//! presets / drift controls never touch the delay.

/// Subtitle delay bound (swarm 03 §7: clamp ±60 s; the slider is
/// narrower, steppers/keys may reach this).
pub const MAX_SUB_DELAY_SECS: f64 = 60.0;
/// Subtitle speed-correction bounds. The real presets live within
/// ±5% (23.976↔25); the wider bound allows damaged-release repair
/// without permitting nonsense like ×10.
pub const MIN_SUB_SPEED: f64 = 0.5;
pub const MAX_SUB_SPEED: f64 = 2.0;
/// Audio delay bound (swarm 04 §10: −2000…+2000 ms).
pub const MAX_AUDIO_DELAY_MS: i32 = 2000;

/// Fps-ratio subtitle speed presets (swarm 03 §7). The factor
/// maps subtitle timestamps authored at one frame rate onto video
/// at another: `sub-speed = authored_fps / video_fps` in mpv's
/// convention of multiplying cue timestamps. A preset is purely
/// a drift correction — it carries no delay, and applying one
/// preserves whatever constant delay is already set.
///
/// Rates delegate to `lighthouse_core::SubtitleFpsPreset` (exact
/// rationals, 23.976 = 24000/1001) so player, core, and the
/// persisted micro-rate can never disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubSpeedPreset {
    /// Subtitles authored for 25 fps, video is 23.976 fps.
    Fps25To23976,
    /// Subtitles authored for 23.976 fps, video is 25 fps.
    Fps23976To25,
    /// Subtitles authored for 24 fps, video is 23.976 fps.
    Fps24To23976,
    /// Subtitles authored for 23.976 fps, video is 24 fps.
    Fps23976To24,
    /// Subtitles authored for 25 fps, video is 24 fps.
    Fps25To24,
    /// Subtitles authored for 24 fps, video is 25 fps.
    Fps24To25,
    /// Drift reset to x1.0. Delay is *not* reset — see
    /// [`SubtitleSync::reset_all`] for clearing both.
    Reset,
}

impl SubSpeedPreset {
    /// Every fps preset (excluding `Reset`), for building a
    /// picker without restating the list.
    pub const ALL: [Self; 6] = [
        Self::Fps25To23976,
        Self::Fps23976To25,
        Self::Fps24To23976,
        Self::Fps23976To24,
        Self::Fps25To24,
        Self::Fps24To25,
    ];

    fn core(self) -> Option<lighthouse_core::SubtitleFpsPreset> {
        use lighthouse_core::SubtitleFpsPreset as Core;
        Some(match self {
            Self::Fps25To23976 => Core::Fps25To23976,
            Self::Fps23976To25 => Core::Fps23976To25,
            Self::Fps24To23976 => Core::Fps24To23976,
            Self::Fps23976To24 => Core::Fps23976To24,
            Self::Fps25To24 => Core::Fps25To24,
            Self::Fps24To25 => Core::Fps24To25,
            Self::Reset => return None,
        })
    }

    /// Drift rate in micro-units (1_000_000 = x1.0), exact.
    pub fn rate_micro(self) -> i32 {
        self.core().map_or(1_000_000, |preset| preset.rate_micro())
    }

    pub fn factor(self) -> f64 {
        f64::from(self.rate_micro()) / 1_000_000.0
    }

    /// Human label naming both frame rates, e.g.
    /// `"25 -> 23.976 fps"`; `"Reset drift (x1.000)"` for `Reset`.
    pub fn label(self) -> &'static str {
        self.core()
            .map_or("Reset drift (x1.000)", |preset| preset.label())
    }

    /// Drift preset for subtitles authored at
    /// `authored_fps_milli` (addon `fpsMilli`: 23976 = 23.976)
    /// played against video at `video_fps_milli`, or `None`
    /// when either rate is not one the presets cover.
    ///
    /// Both rates are required: authored fps alone cannot
    /// derive a correction (25 fps subtitles need x1.042708
    /// against 23.976 video and x1.0 against 25 video), and
    /// guessing the video rate would *introduce* drift. Rates
    /// snap to the nearest preset rate (23.976/24/25) within
    /// 10 milli-fps — live addons report 23980 for 23.976, and
    /// 23.976 vs 24 are only 24 milli apart, so the window
    /// must stay under half that gap. Equal snapped rates give
    /// [`Reset`](Self::Reset); callers must not auto-apply
    /// that over a user's manual drift correction. 29.97/30/
    /// 50 fps and out-of-range values give `None` (no preset
    /// honestly covers them).
    pub fn from_fps_milli(authored_fps_milli: u32, video_fps_milli: u32) -> Option<Self> {
        fn snap(fps_milli: u32) -> Option<u32> {
            [23_976u32, 24_000, 25_000]
                .into_iter()
                .filter(|rate| rate.abs_diff(fps_milli) <= 10)
                .min_by_key(|rate| rate.abs_diff(fps_milli))
        }
        Some(match (snap(authored_fps_milli)?, snap(video_fps_milli)?) {
            (25_000, 23_976) => Self::Fps25To23976,
            (23_976, 25_000) => Self::Fps23976To25,
            (24_000, 23_976) => Self::Fps24To23976,
            (23_976, 24_000) => Self::Fps23976To24,
            (25_000, 24_000) => Self::Fps25To24,
            (24_000, 25_000) => Self::Fps24To25,
            _ => Self::Reset,
        })
    }

    /// The preset matching a persisted micro-rate exactly, if
    /// any, so a restored correction can be labelled by the
    /// preset it came from.
    pub fn from_rate_micro(rate_micro: i32) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|preset| preset.rate_micro() == rate_micro)
    }
}

/// Subtitle sync correction for one subtitle identity.
/// `delay_secs > 0` shows subtitles later; `speed` multiplies cue
/// timestamps before the delay is applied, matching mpv's
/// `sub-speed` + `sub-delay` composition.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SubtitleSync {
    pub delay_secs: f64,
    pub speed: f64,
}

impl Default for SubtitleSync {
    fn default() -> Self {
        Self {
            delay_secs: 0.0,
            speed: 1.0,
        }
    }
}

/// Delay quantized to whole milliseconds — the persisted unit.
/// Without this the float working form could hold sub-ms values
/// (stepper float accumulation, a slider's raw fraction) that
/// [`SubtitleSync::to_persisted_micro`] silently rounded, so a
/// save/restore changed the correction and `is_identity` could
/// stay false on a few 1e-17 s of accumulated error.
fn quantize_delay_secs(delay_secs: f64) -> f64 {
    let quantized =
        (delay_secs.clamp(-MAX_SUB_DELAY_SECS, MAX_SUB_DELAY_SECS) * 1000.0).round() / 1000.0;
    if quantized == 0.0 {
        0.0 // normalize -0.0
    } else {
        quantized
    }
}

/// Drift rate quantized to micro-units — the persisted unit, so
/// every working-form value round-trips exactly (fps presets
/// already are exact micro-rates; ppm steps are too).
fn quantize_speed(speed: f64) -> f64 {
    (speed.clamp(MIN_SUB_SPEED, MAX_SUB_SPEED) * 1_000_000.0).round() / 1_000_000.0
}

impl SubtitleSync {
    /// Validated constructor: non-finite input is rejected
    /// (`None`), finite input is clamped to the documented bounds
    /// and quantized to the persisted units (delay ms, rate
    /// micro), so conversion to/from `SubtitleTiming` is exact.
    pub fn new(delay_secs: f64, speed: f64) -> Option<Self> {
        if !delay_secs.is_finite() || !speed.is_finite() {
            return None;
        }
        Some(Self {
            delay_secs: quantize_delay_secs(delay_secs),
            speed: quantize_speed(speed),
        })
    }

    pub fn is_identity(&self) -> bool {
        self.delay_secs == 0.0 && self.speed == 1.0
    }

    /// Set the constant delay (the delay-slider operation),
    /// clamped; the drift rate is preserved exactly. Non-finite
    /// input is ignored. Returns the applied delay.
    pub fn set_delay_secs(&mut self, delay_secs: f64) -> f64 {
        if delay_secs.is_finite() {
            self.delay_secs = quantize_delay_secs(delay_secs);
        }
        self.delay_secs
    }

    /// Step the delay (50/100/500 ms steps per swarm 03 §7),
    /// clamped; the drift rate is preserved exactly. Returns the
    /// applied delay.
    pub fn step_delay(&mut self, delta_secs: f64) -> f64 {
        if delta_secs.is_finite() {
            self.set_delay_secs(self.delay_secs + delta_secs)
        } else {
            self.delay_secs
        }
    }

    /// Set the drift rate directly (the drift-control operation),
    /// clamped; the constant delay is preserved exactly.
    /// Non-finite input is ignored. Returns the applied rate.
    pub fn set_speed(&mut self, speed: f64) -> f64 {
        if speed.is_finite() {
            self.speed = quantize_speed(speed);
        }
        self.speed
    }

    /// Step the drift rate by parts-per-million (1000 ppm =
    /// x0.001 = 3.6 s/hour), clamped; delay preserved exactly.
    pub fn step_drift_ppm(&mut self, delta_ppm: i32) -> f64 {
        self.set_speed(self.speed + f64::from(delta_ppm) / 1_000_000.0)
    }

    /// Apply an fps-mismatch preset to the drift rate only; the
    /// constant delay is preserved, including for
    /// [`SubSpeedPreset::Reset`] (which resets drift, not delay).
    pub fn apply_preset(&mut self, preset: SubSpeedPreset) {
        self.speed = preset.factor();
    }

    /// Auto-apply the fps preset derived from the subtitle's
    /// authored rate and the video rate (both milli-fps), under
    /// the guards an automatic correction needs — the manual
    /// [`apply_preset`](Self::apply_preset) deliberately has
    /// none of them:
    ///
    /// - either rate unknown/uncovered: no correction is
    ///   derived from authored fps alone (`None`, unchanged);
    /// - equal rates derive [`SubSpeedPreset::Reset`], which is
    ///   *not* auto-applied: "no fps mismatch" must not erase a
    ///   drift correction the user dialled in for another
    ///   reason (`None`, unchanged);
    /// - a non-identity drift already present (manual, restored
    ///   from the scoped row, or two-point calibrated) is never
    ///   overwritten by a derived guess (`None`, unchanged),
    ///   unless it already equals the derived preset, which is
    ///   idempotent and reported as applied;
    /// - the constant delay is preserved exactly, as with every
    ///   drift operation.
    ///
    /// Returns the preset now in effect from this derivation.
    pub fn apply_derived_fps_preset(
        &mut self,
        authored_fps_milli: Option<u32>,
        video_fps_milli: Option<u32>,
    ) -> Option<SubSpeedPreset> {
        let preset = SubSpeedPreset::from_fps_milli(authored_fps_milli?, video_fps_milli?)?;
        if preset == SubSpeedPreset::Reset {
            return None;
        }
        if self.has_drift() && self.speed != preset.factor() {
            return None;
        }
        self.apply_preset(preset);
        Some(preset)
    }

    /// Reset only the constant delay; drift preserved.
    pub fn reset_delay(&mut self) {
        self.delay_secs = 0.0;
    }

    /// Reset only the drift rate; delay preserved.
    pub fn reset_drift(&mut self) {
        self.speed = 1.0;
    }

    /// Reset both components to identity.
    pub fn reset_all(&mut self) {
        *self = Self::default();
    }

    /// Drift expressed as cue-time scaling per hour, in
    /// milliseconds (0 at identity; ~+153_749 for 25->23.976).
    /// The legible drift readout, distinct from the delay.
    pub fn drift_ms_per_hour(&self) -> f64 {
        (self.speed - 1.0) * 3_600_000.0
    }

    /// `true` when a progressive-drift correction is applied.
    pub fn has_drift(&self) -> bool {
        self.speed != 1.0
    }

    /// Two-point calibration: the user marks that the cue
    /// authored at `cue1_secs` should show at `video1_secs`, and
    /// likewise for a second, well-separated cue. Solving both
    /// points yields delay *and* drift together — one point can
    /// only ever determine a delay, which is exactly how drift
    /// gets misdiagnosed as a constant offset. `None` when the
    /// points are non-finite, too close together (<60 s of cue
    /// time, where marking error dominates), or imply a rate /
    /// delay outside the documented bounds.
    pub fn from_two_point_calibration(
        cue1_secs: f64,
        video1_secs: f64,
        cue2_secs: f64,
        video2_secs: f64,
    ) -> Option<Self> {
        if ![cue1_secs, video1_secs, cue2_secs, video2_secs]
            .iter()
            .all(|value| value.is_finite())
        {
            return None;
        }
        let cue_span = cue2_secs - cue1_secs;
        if cue_span.abs() < 60.0 {
            return None;
        }
        let speed = (video2_secs - video1_secs) / cue_span;
        let delay_secs = video1_secs - cue1_secs * speed;
        if !(MIN_SUB_SPEED..=MAX_SUB_SPEED).contains(&speed)
            || !(-MAX_SUB_DELAY_SECS..=MAX_SUB_DELAY_SECS).contains(&delay_secs)
        {
            return None;
        }
        Self::new(delay_secs, speed)
    }

    /// Signed readout naming both components separately, e.g.
    /// `"+0.35s delay, drift +153.7s/hour (x1.042708)"`. The
    /// delay alone is not the whole correction once drift is
    /// applied, and the readout must not imply it is.
    pub fn describe(&self) -> String {
        let delay = if self.delay_secs == 0.0 {
            "0s delay".to_owned()
        } else {
            format!("{:+.2}s delay", self.delay_secs)
        };
        if self.has_drift() {
            format!(
                "{delay}, drift {:+.1}s/hour (x{:.6})",
                self.drift_ms_per_hour() / 1000.0,
                self.speed
            )
        } else {
            format!("{delay}, no drift")
        }
    }

    /// Video time at which a cue authored at `cue_secs` is shown.
    pub fn display_time(&self, cue_secs: f64) -> f64 {
        cue_secs * self.speed + self.delay_secs
    }

    /// Inverse: which authored cue time is on screen at video
    /// time `video_secs` (for snap-to-cue / preview).
    pub fn cue_time_at(&self, video_secs: f64) -> f64 {
        (video_secs - self.delay_secs) / self.speed
    }

    /// Residual sync error at `at_secs` if the true correction is
    /// `truth`: how far off this correction still is at that
    /// point. Used to prove a preset fixes end-of-film drift.
    pub fn residual_error_at(&self, truth: &SubtitleSync, at_secs: f64) -> f64 {
        self.display_time(at_secs) - truth.display_time(at_secs)
    }

    /// Lossless persistence encoding: `(delay_ms, rate_micro)`,
    /// the `lighthouse_core::SubtitleTiming` integer form. Micro
    /// precision is required — milli rounding of an fps preset
    /// is ~2 s wrong by the end of a two-hour film.
    pub fn to_persisted_micro(&self) -> (i32, i32) {
        // Fields are pub, so a hand-built/corrupt value can hold
        // NaN/inf/out-of-bounds: sanitize per component instead
        // of casting NaN to 0 and letting the timing clamp turn
        // it into a x0.5 drift correction (team-13). A finite
        // component survives a garbage sibling.
        let clean = self.sanitized();
        (
            (clean.delay_secs * 1000.0).round() as i32,
            (clean.speed * 1_000_000.0).round() as i32,
        )
    }

    /// Per-component sanitization for pub-field values:
    /// non-finite delay -> 0, non-finite speed -> x1.0, finite
    /// values clamped to the documented bounds.
    pub fn sanitized(&self) -> Self {
        Self {
            delay_secs: if self.delay_secs.is_finite() {
                quantize_delay_secs(self.delay_secs)
            } else {
                0.0
            },
            speed: if self.speed.is_finite() {
                quantize_speed(self.speed)
            } else {
                1.0
            },
        }
    }

    /// Restore from [`to_persisted_micro`](Self::to_persisted_micro).
    /// Corrupt rows clamp instead of breaking playback.
    pub fn from_persisted_micro(delay_ms: i32, rate_micro: i32) -> Self {
        Self::new(
            f64::from(delay_ms) / 1000.0,
            f64::from(rate_micro) / 1_000_000.0,
        )
        .unwrap_or_default()
    }

    /// Legacy milli persistence encoding (swarm 03 §9 draft).
    /// Lossy for drift rates; kept only so old values can be
    /// read. New code uses
    /// [`to_persisted_micro`](Self::to_persisted_micro) /
    /// [`to_timing`](Self::to_timing).
    pub fn to_persisted(&self) -> (i32, i32) {
        let clean = self.sanitized();
        (
            (clean.delay_secs * 1000.0).round() as i32,
            (clean.speed * 1000.0).round() as i32,
        )
    }

    pub fn from_persisted(delay_ms: i32, speed_milli: i32) -> Self {
        // Corrupt rows clamp instead of breaking playback.
        Self::new(delay_ms as f64 / 1000.0, speed_milli as f64 / 1000.0).unwrap_or_default()
    }

    /// The canonical persisted form (`lighthouse_core::SubtitleTiming`),
    /// for scoped storage via `lighthouse-db`.
    pub fn to_timing(&self) -> lighthouse_core::SubtitleTiming {
        let (delay_ms, rate_micro) = self.to_persisted_micro();
        lighthouse_core::SubtitleTiming::clamped(i64::from(delay_ms), i64::from(rate_micro))
    }

    /// Restore the working form from a persisted timing.
    pub fn from_timing(timing: lighthouse_core::SubtitleTiming) -> Self {
        Self::from_persisted_micro(timing.delay_ms(), timing.rate_micro())
    }
}

/// Audio delay scopes (swarm 04 §10): device + global + per-title,
/// summed. The panel stepper edits the title scope; the total is
/// what mpv's `audio-delay` receives. Positive = audio later.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioDelay {
    pub device_ms: i32,
    pub global_ms: i32,
    pub title_ms: i32,
}

impl AudioDelay {
    pub fn total_ms(&self) -> i32 {
        // Sum in i64, then clamp: the fields are pub and a
        // corrupt persisted value can hold i32 extremes, where
        // i32 addition panics in debug and wraps in release
        // (MAX+MAX -> -2) instead of clamping (CB-5). i64 also
        // keeps mixed extremes exact, unlike a saturating chain.
        (i64::from(self.device_ms) + i64::from(self.global_ms) + i64::from(self.title_ms)).clamp(
            i64::from(-MAX_AUDIO_DELAY_MS),
            i64::from(MAX_AUDIO_DELAY_MS),
        ) as i32
    }

    /// mpv `audio-delay` value in seconds (positive delays audio).
    pub fn mpv_seconds(&self) -> f64 {
        self.total_ms() as f64 / 1000.0
    }

    /// Step the per-title scope (25 ms, Shift = 5 ms), clamped so
    /// the *total* stays in bounds; returns the new total.
    pub fn step_title(&mut self, delta_ms: i32) -> i32 {
        // Clamp so the *total* stays in bounds (the documented
        // contract): clamping only the title scope let a device
        // offset create invisible overshoot the stepper then
        // had to unwind through dead steps (team-13). i64 for
        // the same CB-5 reason as `total_ms`; the title value
        // itself may legitimately sit outside +/-MAX when the
        // other scopes offset it, and is stored as i32.
        let other = i64::from(self.device_ms) + i64::from(self.global_ms);
        let lo = i64::from(-MAX_AUDIO_DELAY_MS) - other;
        let hi = i64::from(MAX_AUDIO_DELAY_MS) - other;
        self.title_ms = (i64::from(self.title_ms) + i64::from(delta_ms))
            .clamp(lo, hi)
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        self.total_ms()
    }

    /// Signed readout with the mandatory direction word
    /// (swarm 04 §10: the number alone is not enough).
    pub fn describe_total(&self) -> String {
        match self.total_ms() {
            0 => "0ms".to_owned(),
            ms if ms > 0 => format!("+{ms}ms (audio later)"),
            ms => format!("{ms}ms (audio earlier)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_clamp_and_non_finite_rejected() {
        assert_eq!(SubtitleSync::new(f64::NAN, 1.0), None);
        assert_eq!(SubtitleSync::new(0.0, f64::INFINITY), None);
        let clamped = SubtitleSync::new(999.0, 99.0).unwrap();
        assert_eq!(clamped.delay_secs, MAX_SUB_DELAY_SECS);
        assert_eq!(clamped.speed, MAX_SUB_SPEED);
        let clamped = SubtitleSync::new(-999.0, 0.01).unwrap();
        assert_eq!(clamped.delay_secs, -MAX_SUB_DELAY_SECS);
        assert_eq!(clamped.speed, MIN_SUB_SPEED);
    }

    #[test]
    fn fps_preset_fixes_end_of_film_drift() {
        // 25 fps-authored subs on 23.976 video, 2 h film: without
        // correction the last cue is ~5 minutes early; with the
        // preset, residual error is <100 ms (SPI-08 test).
        let truth = SubtitleSync::new(0.0, SubSpeedPreset::Fps25To23976.factor()).unwrap();
        let uncorrected = SubtitleSync::default();
        assert!(uncorrected.residual_error_at(&truth, 7200.0).abs() > 60.0);
        let mut fixed = SubtitleSync::default();
        fixed.apply_preset(SubSpeedPreset::Fps25To23976);
        assert!(fixed.residual_error_at(&truth, 7200.0).abs() < 0.1);
        // Delay + speed compose and invert.
        let sync = SubtitleSync::new(0.35, fixed.speed).unwrap();
        assert!((sync.cue_time_at(sync.display_time(3600.0)) - 3600.0).abs() < 1e-9);
    }

    #[test]
    fn fps_milli_maps_to_drift_preset_only_with_both_rates() {
        use SubSpeedPreset as P;
        // Every preset pair, exact live spellings.
        for (authored, video, expected) in [
            (25_000, 23_976, P::Fps25To23976),
            (23_976, 25_000, P::Fps23976To25),
            (24_000, 23_976, P::Fps24To23976),
            (23_976, 24_000, P::Fps23976To24),
            (25_000, 24_000, P::Fps25To24),
            (24_000, 25_000, P::Fps24To25),
            (23_976, 23_976, P::Reset),
            // Live addons report 23980 for 23.976: snaps, and
            // must not snap to 24 (24 milli away).
            (23_980, 25_000, P::Fps23976To25),
            (25_000, 23_980, P::Fps25To23976),
        ] {
            assert_eq!(
                P::from_fps_milli(authored, video),
                Some(expected),
                "{authored}->{video}"
            );
        }
        // Rates no preset covers / junk: no guessed correction.
        for (authored, video) in [
            (29_970, 23_976),
            (30_000, 25_000),
            (50_000, 25_000),
            (25_000, 29_970),
            (0, 25_000),
            (25_000, 0),
            (23_950, 25_000),
            (120_000, 23_976),
            (u32::MAX, 25_000),
        ] {
            assert_eq!(
                P::from_fps_milli(authored, video),
                None,
                "{authored}->{video}"
            );
        }
        // Direction: authored/video, matching sub-speed.
        assert!(P::from_fps_milli(25_000, 23_976).unwrap().factor() > 1.0);
        assert!(P::from_fps_milli(23_976, 25_000).unwrap().factor() < 1.0);
    }

    #[test]
    fn persisted_round_trip_and_corrupt_rows_clamp() {
        let sync = SubtitleSync::new(0.35, 1.043).unwrap();
        let (delay_ms, speed_milli) = sync.to_persisted();
        assert_eq!((delay_ms, speed_milli), (350, 1043));
        let restored = SubtitleSync::from_persisted(delay_ms, speed_milli);
        assert!((restored.delay_secs - 0.35).abs() < 1e-9);
        let corrupt = SubtitleSync::from_persisted(i32::MAX, -5);
        assert_eq!(corrupt.delay_secs, MAX_SUB_DELAY_SECS);
        assert_eq!(corrupt.speed, MIN_SUB_SPEED);
    }

    #[test]
    fn delay_and_drift_controls_never_touch_each_other() {
        let mut sync = SubtitleSync::default();
        sync.apply_preset(SubSpeedPreset::Fps25To23976);
        let rate = sync.speed;
        // Delay slider/steppers preserve drift exactly.
        sync.set_delay_secs(0.35);
        sync.step_delay(0.1);
        assert_eq!(sync.speed, rate);
        assert!((sync.delay_secs - 0.45).abs() < 1e-12);
        // Drift controls/presets preserve delay exactly.
        sync.step_drift_ppm(1000);
        assert!((sync.delay_secs - 0.45).abs() < 1e-12);
        sync.apply_preset(SubSpeedPreset::Fps23976To25);
        assert!((sync.delay_secs - 0.45).abs() < 1e-12);
        // Reset preset resets drift only, not the dialled-in delay.
        sync.apply_preset(SubSpeedPreset::Reset);
        assert_eq!(sync.speed, 1.0);
        assert!((sync.delay_secs - 0.45).abs() < 1e-12);
        // Separate resets, then both.
        sync.apply_preset(SubSpeedPreset::Fps25To24);
        sync.reset_delay();
        assert_eq!(sync.delay_secs, 0.0);
        assert!(sync.has_drift());
        sync.set_delay_secs(-0.2);
        sync.reset_drift();
        assert_eq!(sync.speed, 1.0);
        assert_eq!(sync.delay_secs, -0.2);
        sync.apply_preset(SubSpeedPreset::Fps24To25);
        sync.reset_all();
        assert!(sync.is_identity());
        // Non-finite control input is ignored, not propagated.
        sync.set_delay_secs(f64::NAN);
        sync.set_speed(f64::INFINITY);
        assert!(sync.is_identity());
    }

    #[test]
    fn preset_rates_exact_and_labelled() {
        let expected = [
            (SubSpeedPreset::Fps25To23976, 1_042_708, "25 -> 23.976 fps"),
            (SubSpeedPreset::Fps23976To25, 959_041, "23.976 -> 25 fps"),
            (SubSpeedPreset::Fps24To23976, 1_001_000, "24 -> 23.976 fps"),
            (SubSpeedPreset::Fps23976To24, 999_001, "23.976 -> 24 fps"),
            (SubSpeedPreset::Fps25To24, 1_041_667, "25 -> 24 fps"),
            (SubSpeedPreset::Fps24To25, 960_000, "24 -> 25 fps"),
        ];
        for (preset, rate_micro, label) in expected {
            assert_eq!(preset.rate_micro(), rate_micro);
            assert_eq!(preset.label(), label);
            assert_eq!(SubSpeedPreset::from_rate_micro(rate_micro), Some(preset));
            // Player factor and core preset agree exactly.
            assert_eq!(preset.factor(), f64::from(rate_micro) / 1_000_000.0);
        }
        assert_eq!(SubSpeedPreset::Reset.rate_micro(), 1_000_000);
        assert_eq!(SubSpeedPreset::from_rate_micro(1_000_000), None);
    }

    #[test]
    fn two_point_calibration_solves_delay_and_drift() {
        // Truth: +0.35 s delay and the 25->23.976 drift. Marks at
        // 10 min and 110 min recover both components.
        let truth = SubtitleSync::new(0.35, SubSpeedPreset::Fps25To23976.factor()).unwrap();
        let solved = SubtitleSync::from_two_point_calibration(
            600.0,
            truth.display_time(600.0),
            6600.0,
            truth.display_time(6600.0),
        )
        .unwrap();
        assert!((solved.delay_secs - 0.35).abs() < 1e-9);
        assert!((solved.speed - truth.speed).abs() < 1e-12);
        // A delay-only fit to the first mark is minutes off at
        // the second: one point cannot determine drift.
        let delay_only = SubtitleSync::new(truth.display_time(600.0) - 600.0, 1.0).unwrap();
        assert!(delay_only.residual_error_at(&truth, 6600.0).abs() > 60.0);
        // Too-close / non-finite / absurd marks are rejected.
        assert_eq!(
            SubtitleSync::from_two_point_calibration(600.0, 600.0, 630.0, 630.0),
            None
        );
        assert_eq!(
            SubtitleSync::from_two_point_calibration(0.0, f64::NAN, 3600.0, 3600.0),
            None
        );
        assert_eq!(
            SubtitleSync::from_two_point_calibration(0.0, 0.0, 3600.0, 36000.0),
            None
        );
    }

    #[test]
    fn micro_persistence_is_lossless_milli_is_not() {
        let mut sync = SubtitleSync::new(0.35, 1.0).unwrap();
        sync.apply_preset(SubSpeedPreset::Fps25To23976);
        let (delay_ms, rate_micro) = sync.to_persisted_micro();
        assert_eq!((delay_ms, rate_micro), (350, 1_042_708));
        let restored = SubtitleSync::from_persisted_micro(delay_ms, rate_micro);
        assert_eq!(restored, sync);
        // End-of-film error after micro restore: sub-millisecond.
        assert!(restored.residual_error_at(&sync, 7200.0).abs() < 0.001);
        // The legacy milli encoding loses ~2 s over the same film:
        // exactly why it must not be used for drift.
        let (delay_ms, speed_milli) = sync.to_persisted();
        let legacy = SubtitleSync::from_persisted(delay_ms, speed_milli);
        assert!(legacy.residual_error_at(&sync, 7200.0).abs() > 1.0);
        // Corrupt micro rows clamp.
        let corrupt = SubtitleSync::from_persisted_micro(i32::MAX, -5);
        assert_eq!(corrupt.delay_secs, MAX_SUB_DELAY_SECS);
        assert_eq!(corrupt.speed, MIN_SUB_SPEED);
        // Core timing conversion round-trips exactly.
        let timing = sync.to_timing();
        assert_eq!(timing.delay_ms(), 350);
        assert_eq!(timing.rate_micro(), 1_042_708);
        assert_eq!(SubtitleSync::from_timing(timing), sync);
        // Readout names both components.
        assert_eq!(
            sync.describe(),
            "+0.35s delay, drift +153.7s/hour (x1.042708)"
        );
        assert_eq!(SubtitleSync::default().describe(), "0s delay, no drift");
    }

    #[test]
    fn working_form_quantizes_to_persisted_units() {
        // Sub-ms / sub-micro input rounds to the persisted unit
        // up front, so save/restore is exact instead of silently
        // changing the correction.
        let sync = SubtitleSync::new(0.123_4, 1.042_708_4).unwrap();
        assert_eq!(sync.delay_secs, 0.123);
        assert_eq!(sync.speed, 1.042_708);
        assert_eq!(SubtitleSync::from_timing(sync.to_timing()), sync);
        // Stepper float accumulation cannot leave a non-identity
        // epsilon: +100 ms three times, then -300 ms, is identity.
        let mut stepped = SubtitleSync::default();
        for _ in 0..3 {
            stepped.step_delay(0.1);
        }
        assert_eq!(stepped.delay_secs, 0.3);
        stepped.step_delay(-0.3);
        assert!(stepped.is_identity(), "{stepped:?}");
        assert_eq!(stepped.to_persisted_micro(), (0, 1_000_000));
        // Negative zero is normalized away.
        assert_eq!(SubtitleSync::new(-0.000_4, 1.0).unwrap().delay_secs, 0.0);
        assert!(SubtitleSync::new(-0.000_4, 1.0)
            .unwrap()
            .delay_secs
            .is_sign_positive());
    }

    #[test]
    fn derived_fps_preset_never_overwrites_manual_correction() {
        // Identity drift + both rates: preset applies, delay kept.
        let mut sync = SubtitleSync::new(0.35, 1.0).unwrap();
        assert_eq!(
            sync.apply_derived_fps_preset(Some(25_000), Some(23_976)),
            Some(SubSpeedPreset::Fps25To23976)
        );
        assert_eq!(sync.delay_secs, 0.35);
        assert!(sync.has_drift());
        // Idempotent re-derivation (track-list echo) still reports.
        assert_eq!(
            sync.apply_derived_fps_preset(Some(25_000), Some(23_976)),
            Some(SubSpeedPreset::Fps25To23976)
        );
        // Equal rates derive Reset, which must not erase drift.
        assert_eq!(
            sync.apply_derived_fps_preset(Some(23_976), Some(23_976)),
            None
        );
        assert_eq!(sync.speed, SubSpeedPreset::Fps25To23976.factor());
        // A different derived preset does not overwrite the
        // drift already present (manual/restored/calibrated).
        assert_eq!(
            sync.apply_derived_fps_preset(Some(23_976), Some(25_000)),
            None
        );
        assert_eq!(sync.speed, SubSpeedPreset::Fps25To23976.factor());
        // Missing or uncovered rates derive nothing.
        let mut fresh = SubtitleSync::default();
        assert_eq!(fresh.apply_derived_fps_preset(Some(25_000), None), None);
        assert_eq!(fresh.apply_derived_fps_preset(None, Some(23_976)), None);
        assert_eq!(
            fresh.apply_derived_fps_preset(Some(29_970), Some(23_976)),
            None
        );
        assert!(fresh.is_identity());
    }

    #[test]
    fn audio_delay_scopes_sum_clamp_and_describe() {
        let mut delay = AudioDelay {
            device_ms: 150,
            global_ms: 0,
            title_ms: 30,
        };
        assert_eq!(delay.total_ms(), 180);
        assert_eq!(delay.describe_total(), "+180ms (audio later)");
        assert!((delay.mpv_seconds() - 0.18).abs() < 1e-9);
        delay.step_title(-25);
        assert_eq!(delay.total_ms(), 155);
        delay.title_ms = -5000;
        assert_eq!(delay.total_ms(), -MAX_AUDIO_DELAY_MS);
        assert_eq!(delay.describe_total(), "-2000ms (audio earlier)");
        assert_eq!(AudioDelay::default().describe_total(), "0ms");
    }

    #[test]
    fn nan_sync_persists_as_identity_not_half_speed() {
        let garbage = SubtitleSync {
            delay_secs: f64::NAN,
            speed: f64::NAN,
        };
        assert_eq!(garbage.to_persisted_micro(), (0, 1_000_000));
        assert_eq!(garbage.to_timing().rate_micro(), 1_000_000);
        assert_eq!(garbage.to_persisted(), (0, 1000));
        // A finite component survives a garbage sibling.
        let mixed = SubtitleSync {
            delay_secs: 0.35,
            speed: f64::INFINITY,
        };
        assert_eq!(mixed.to_persisted_micro(), (350, 1_000_000));
        // Out-of-bounds finite values clamp, never wrap.
        let huge = SubtitleSync {
            delay_secs: 1e9,
            speed: 1e9,
        };
        assert_eq!(huge.to_persisted_micro(), (60_000, 2_000_000));
    }

    #[test]
    fn audio_delay_stepper_has_no_dead_zone() {
        // Device offset 1500: stepping +500 reaches the +2000
        // total cap exactly once; further + steps stay, and the
        // first - step moves immediately (no unwinding).
        let mut delay = AudioDelay {
            device_ms: 1500,
            global_ms: 0,
            title_ms: 0,
        };
        assert_eq!(delay.step_title(500), 2000);
        assert_eq!(delay.step_title(500), 2000);
        assert_eq!(delay.step_title(500), 2000);
        assert_eq!(delay.title_ms, 500);
        assert_eq!(delay.step_title(-500), 1500);
        assert_eq!(delay.step_title(-4000), -2000);
        assert_eq!(delay.step_title(25), -1975);
    }

    #[test]
    fn audio_delay_extremes_clamp_instead_of_overflowing() {
        // CB-5: fields are pub and a corrupt persisted value can
        // hold i32 extremes. Debug panicked on the add; release
        // (no overflow-checks) wrapped MAX+MAX to -2 ms, turning
        // a huge positive delay into a small negative one.
        let huge = AudioDelay {
            device_ms: i32::MAX,
            global_ms: i32::MAX,
            title_ms: 0,
        };
        assert_eq!(huge.total_ms(), MAX_AUDIO_DELAY_MS);
        let huge_negative = AudioDelay {
            device_ms: i32::MIN,
            global_ms: i32::MIN,
            title_ms: 0,
        };
        assert_eq!(huge_negative.total_ms(), -MAX_AUDIO_DELAY_MS);
        // Mixed extremes: the exact sum (MAX+MAX+MIN = MAX-1)
        // still clamps positive; a saturating-add chain would
        // collapse this to -1.
        let mixed = AudioDelay {
            device_ms: i32::MAX,
            global_ms: i32::MAX,
            title_ms: i32::MIN,
        };
        assert_eq!(mixed.total_ms(), MAX_AUDIO_DELAY_MS);
        // Stepping from an extreme clamps, never wraps/panics.
        let mut stepped = AudioDelay {
            title_ms: i32::MAX,
            ..AudioDelay::default()
        };
        assert_eq!(stepped.step_title(i32::MAX), MAX_AUDIO_DELAY_MS);
        assert_eq!(stepped.title_ms, MAX_AUDIO_DELAY_MS);
        let mut stepped = AudioDelay {
            title_ms: i32::MIN,
            ..AudioDelay::default()
        };
        assert_eq!(stepped.step_title(i32::MIN), -MAX_AUDIO_DELAY_MS);
        assert_eq!(stepped.title_ms, -MAX_AUDIO_DELAY_MS);
    }
}
