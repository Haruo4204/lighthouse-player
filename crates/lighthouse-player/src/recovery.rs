//! Playback recovery policy: stall watchdog, resume-reconnect,
//! frame-progress watchdog with one-shot software-decode fallback
//! (SPI-03, SPI-04, SPI-26).
//!
//! Pure and clock-injected: the caller passes a monotonic
//! `now_secs` (any epoch) to [`RecoveryPolicy::observe`]; no
//! `Instant`, no threads, no I/O, so every path is deterministic
//! in tests. The policy only *decides*; [`crate::Player`] executes
//! the decision against the engine and surfaces it for UI copy
//! ("connection lost — retrying", never an infinite spinner).
//!
//! Bounds are the point: reconnect seeks are capped with backoff,
//! the software-decode fallback fires at most once per load, and
//! after the budget is spent the policy gives up with a named
//! reason instead of looping forever.
//!
//! Hwdec fallback ladder (SPI-05): the caller feeds each
//! `hwdec-current` verdict ([`crate::compat::verify_hwdec`]) to
//! [`RecoveryPolicy::note_hwdec_verdict`]. Hardware confirmed →
//! a later freeze/start failure spends the one software retry.
//! Already software (expected or silent fallback) → the retry
//! rung is skipped entirely, because `hwdec=no` on a stream
//! already software-decoding changes nothing and claiming a
//! "fallback" happened would be dishonest; the silent-fallback
//! case instead queues a one-shot notice. Never reported →
//! after [`HWDEC_VERIFY_TIMEOUT_SECS`] the load is marked
//! unverified with a notice, never upgraded to a hardware claim
//! and never retried blind.

use crate::compat::HwdecVerdict;

/// How long `hwdec-current` may stay unreported after the caller
/// first notes an `Unknown` verdict before the load is honestly
/// marked unverified. mpv reports it around file load; 10 s is
/// generous without leaving diagnostics claiming "checking"
/// for a whole film.
pub const HWDEC_VERIFY_TIMEOUT_SECS: f64 = 10.0;

/// Tunable watchdog thresholds. Defaults from SPI-03/04 evidence:
/// idle connections die around ~45 s of pause; a stall that has
/// not recovered in ~15 s is not going to; first frame should
/// arrive well inside 30 s even on a slow host.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WatchdogConfig {
    /// `Loading` with no file-loaded/start beyond this = init or
    /// network-open failure.
    pub load_timeout_secs: f64,
    /// File loaded but playback never started beyond this =
    /// decode/init failure → software-decode retry once.
    pub start_timeout_secs: f64,
    /// Continuous `Buffering` beyond this = stall → reconnect seek.
    pub stall_timeout_secs: f64,
    /// `Playing` but position not advancing beyond this =
    /// frame-progress failure (black picture / frozen decoder).
    pub frame_progress_timeout_secs: f64,
    /// Pause longer than this: on resume, exact-seek to the
    /// current position to force a fresh range request (the idle
    /// connection is presumed dead, SPI-03).
    pub long_pause_reconnect_secs: f64,
    /// Maximum reconnect seeks per load before giving up.
    pub max_reconnects: u32,
    /// First reconnect backoff; doubles per attempt, capped.
    pub backoff_base_secs: f64,
    pub backoff_cap_secs: f64,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            load_timeout_secs: 30.0,
            start_timeout_secs: 15.0,
            stall_timeout_secs: 15.0,
            frame_progress_timeout_secs: 10.0,
            long_pause_reconnect_secs: 45.0,
            max_reconnects: 3,
            backoff_base_secs: 1.0,
            backoff_cap_secs: 8.0,
        }
    }
}

/// Hard cap on reconnect seeks per load, whatever a caller
/// configures: recovery is bounded (<= 3), never a retry loop.
pub(crate) const MAX_RECONNECTS_PER_LOAD: u32 = 3;

impl WatchdogConfig {
    /// Clamp a caller-supplied config to values that keep every
    /// watchdog able to fire: non-finite/non-positive timeouts
    /// (which would spin forever) fall back to the defaults,
    /// absurd timeouts/backoffs are capped, and reconnects are
    /// capped at [`MAX_RECONNECTS_PER_LOAD`].
    fn sanitized(self) -> Self {
        let d = Self::default();
        let timeout = |v: f64, default: f64, cap: f64| {
            if v.is_finite() && v > 0.0 {
                v.min(cap)
            } else {
                default
            }
        };
        let backoff = |v: f64, default: f64| {
            if v.is_finite() && v >= 0.0 {
                v.min(60.0)
            } else {
                default
            }
        };
        Self {
            load_timeout_secs: timeout(self.load_timeout_secs, d.load_timeout_secs, 300.0),
            start_timeout_secs: timeout(self.start_timeout_secs, d.start_timeout_secs, 300.0),
            stall_timeout_secs: timeout(self.stall_timeout_secs, d.stall_timeout_secs, 300.0),
            frame_progress_timeout_secs: timeout(
                self.frame_progress_timeout_secs,
                d.frame_progress_timeout_secs,
                300.0,
            ),
            long_pause_reconnect_secs: timeout(
                self.long_pause_reconnect_secs,
                d.long_pause_reconnect_secs,
                3600.0,
            ),
            max_reconnects: self.max_reconnects.min(MAX_RECONNECTS_PER_LOAD),
            backoff_base_secs: backoff(self.backoff_base_secs, d.backoff_base_secs),
            backoff_cap_secs: backoff(self.backoff_cap_secs, d.backoff_cap_secs),
        }
    }

    fn backoff(&self, attempt: u32) -> f64 {
        let scaled = self.backoff_base_secs * 2f64.powi(attempt.saturating_sub(1) as i32);
        scaled.min(self.backoff_cap_secs).max(0.0)
    }
}

/// What the player should do now. `generation` ties the action to
/// one load; actions from a previous load must be ignored.
#[derive(Debug, Clone, PartialEq)]
pub enum RecoveryAction {
    /// Exact-seek to `position_secs` to force a fresh connection /
    /// range request. `attempt` is 1-based.
    ReconnectSeek {
        generation: u64,
        position_secs: f64,
        attempt: u32,
    },
    /// Retry once with software decoding (`hwdec=no`), then seek
    /// back to `position_secs`. Never repeated within one load.
    SoftwareDecodeRetry { generation: u64, position_secs: f64 },
    /// Budget spent. Enter `Error` with this plain-language reason
    /// (never a URL) instead of spinning forever.
    GiveUp {
        generation: u64,
        reason: &'static str,
    },
}

/// Snapshot of playback the policy reasons about. Decoupled from
/// `PlayerState` so the policy is testable in isolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservedState {
    Idle,
    Loading,
    Buffering,
    Playing,
    Paused,
    Ended,
    Error,
}

/// Stateful recovery policy for one player. Reset per load via
/// [`RecoveryPolicy::begin_load`].
#[derive(Debug, Clone)]
pub struct RecoveryPolicy {
    config: WatchdogConfig,
    generation: u64,
    state: ObservedState,
    state_since: f64,
    file_loaded: bool,
    /// When the file-loaded event was first observed; the
    /// start watchdog measures from here, not from load start
    /// (a slow open must not eat the start window). `None`
    /// while the stamp is pending the next `observe` tick.
    file_loaded_at: Option<f64>,
    started: bool,
    last_position: f64,
    /// Position at the last credited advance. `note_position`
    /// compares against this anchor, not the previous report, so
    /// frequent small-step reports (10 Hz, slow speed) accumulate
    /// into a credited advance instead of never reaching the
    /// per-report threshold (P0 frame-watchdog false fire).
    advance_anchor: f64,
    last_advance_at: f64,
    /// Seconds spent in `Playing`/`Buffering` since the last
    /// credited advance (pause/loading time excluded). Bounds
    /// Buffering<->Playing flapping that trips neither continuous
    /// watchdog: only real advance, leaving pause, a recovery
    /// action, or a new load clears it.
    no_advance_accum_secs: f64,
    /// Last timestamp the accumulator was advanced to.
    accum_last_at: f64,
    paused_since: Option<f64>,
    reconnects_used: u32,
    software_retry_used: bool,
    /// Last known (non-`Unknown`) hwdec verdict this load.
    hwdec_verdict: Option<HwdecVerdict>,
    /// First `Unknown` report with no known verdict yet.
    hwdec_unknown_since: Option<f64>,
    /// Verify deadline passed with no report: honest unknown.
    hwdec_unverified: bool,
    /// One-shot user notice queued by the ladder.
    hwdec_notice: Option<&'static str>,
    /// Earliest time the next recovery action may fire (backoff).
    next_action_at: f64,
    gave_up: bool,
}

impl Default for RecoveryPolicy {
    fn default() -> Self {
        Self::new(WatchdogConfig::default())
    }
}

impl RecoveryPolicy {
    pub fn new(config: WatchdogConfig) -> Self {
        Self {
            config: config.sanitized(),
            generation: 0,
            state: ObservedState::Idle,
            state_since: 0.0,
            file_loaded: false,
            file_loaded_at: None,
            started: false,
            last_position: 0.0,
            advance_anchor: 0.0,
            last_advance_at: 0.0,
            no_advance_accum_secs: 0.0,
            accum_last_at: 0.0,
            paused_since: None,
            reconnects_used: 0,
            software_retry_used: false,
            hwdec_verdict: None,
            hwdec_unknown_since: None,
            hwdec_unverified: false,
            hwdec_notice: None,
            next_action_at: 0.0,
            gave_up: false,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn reconnects_used(&self) -> u32 {
        self.reconnects_used
    }

    pub fn software_retry_used(&self) -> bool {
        self.software_retry_used
    }

    /// Feed a `verify_hwdec(requested, hwdec-current, probe)`
    /// verdict for this load; returns the effective verdict.
    /// After the one-shot software retry, software is what we
    /// asked for, so a `SoftwareUnexpected` report is
    /// reinterpreted as expected rather than re-warning. A
    /// transient `Unknown` never erases a known verdict. The
    /// first silent-fallback report queues a one-shot notice
    /// (see [`Self::take_hwdec_notice`]); no retry is fired for
    /// it — the stream is already software-decoding.
    pub fn note_hwdec_verdict(&mut self, now_secs: f64, verdict: HwdecVerdict) -> HwdecVerdict {
        if !now_secs.is_finite() {
            return self.hwdec_verdict();
        }
        let verdict = if self.software_retry_used && verdict == HwdecVerdict::SoftwareUnexpected {
            HwdecVerdict::SoftwareExpected
        } else {
            verdict
        };
        match verdict {
            HwdecVerdict::Unknown => {
                if self.hwdec_verdict.is_none() && self.hwdec_unknown_since.is_none() {
                    self.hwdec_unknown_since = Some(now_secs);
                }
            }
            known => {
                if known == HwdecVerdict::SoftwareUnexpected
                    && self.hwdec_verdict != Some(HwdecVerdict::SoftwareUnexpected)
                    && self.hwdec_notice.is_none()
                {
                    self.hwdec_notice = known.notice();
                }
                self.hwdec_verdict = Some(known);
                self.hwdec_unknown_since = None;
                self.hwdec_unverified = false;
            }
        }
        self.hwdec_verdict()
    }

    /// Effective verdict this load: the last known report, or
    /// `Unknown` when mpv has not (recognisably) reported.
    pub fn hwdec_verdict(&self) -> HwdecVerdict {
        self.hwdec_verdict.unwrap_or(HwdecVerdict::Unknown)
    }

    /// `true` when the verify deadline passed with no report.
    /// Distinct from merely not-yet-reported; UI/diagnostics
    /// must say "couldn't confirm", never "hardware".
    pub fn hwdec_unverified(&self) -> bool {
        self.hwdec_unverified
    }

    /// Take the ladder's one-shot plain-language notice, if
    /// any (silent software fallback, unverified hwdec, or the
    /// software retry firing). Each queues at most once per
    /// load and a queued notice is never overwritten.
    pub fn take_hwdec_notice(&mut self) -> Option<&'static str> {
        self.hwdec_notice.take()
    }

    /// The queued notice without consuming it, for snapshots:
    /// the UI shows it until the caller takes it via
    /// [`Self::take_hwdec_notice`].
    pub fn hwdec_notice(&self) -> Option<&'static str> {
        self.hwdec_notice
    }

    /// Shift every clock timestamp by `delta_secs` (P3-10): a
    /// load stamped before the caller ever supplied a monotonic
    /// clock gets its epoch from the first real tick, so the
    /// gap between the stale stamp and that tick is not counted
    /// as load/stall/freeze time. Durations already accumulated
    /// are unchanged; a non-positive or non-finite delta is a
    /// no-op (the clock never runs backwards here).
    pub fn rebase_epoch(&mut self, delta_secs: f64) {
        if !delta_secs.is_finite() || delta_secs <= 0.0 {
            return;
        }
        self.state_since += delta_secs;
        self.last_advance_at += delta_secs;
        self.accum_last_at += delta_secs;
        self.next_action_at += delta_secs;
        if let Some(since) = &mut self.paused_since {
            *since += delta_secs;
        }
        if let Some(since) = &mut self.hwdec_unknown_since {
            *since += delta_secs;
        }
        if let Some(at) = &mut self.file_loaded_at {
            *at += delta_secs;
        }
    }

    fn already_software(&self) -> bool {
        self.hwdec_verdict.is_some_and(|v| v.is_software())
    }

    /// Start tracking a new load. Bumps the generation (invalidating
    /// any outstanding action) and resets the recovery budget:
    /// one software retry + `max_reconnects` per load, never more.
    pub fn begin_load(&mut self, now_secs: f64, resume_secs: f64) -> u64 {
        // A non-finite clock/position must not poison the
        // watchdogs or the preserved resume point: `f64::max`
        // alone let `+inf` through as a seek target.
        let now_secs = if now_secs.is_finite() { now_secs } else { 0.0 };
        let resume_secs = if resume_secs.is_finite() && resume_secs > 0.0 {
            resume_secs
        } else {
            0.0
        };
        self.generation = self.generation.wrapping_add(1);
        self.state = ObservedState::Loading;
        self.state_since = now_secs;
        self.file_loaded = false;
        self.file_loaded_at = None;
        self.started = false;
        self.last_position = resume_secs;
        self.advance_anchor = self.last_position;
        self.last_advance_at = now_secs;
        self.no_advance_accum_secs = 0.0;
        self.accum_last_at = now_secs;
        self.paused_since = None;
        self.reconnects_used = 0;
        self.software_retry_used = false;
        self.hwdec_verdict = None;
        self.hwdec_unknown_since = None;
        self.hwdec_unverified = false;
        self.hwdec_notice = None;
        self.next_action_at = now_secs;
        self.gave_up = false;
        self.generation
    }

    pub fn note_file_loaded(&mut self) {
        self.file_loaded = true;
    }

    /// [`Self::note_file_loaded`] with the event time, so the
    /// start watchdog measures from file-loaded even when the
    /// next `observe` tick is late. First report wins.
    pub fn note_file_loaded_at(&mut self, now_secs: f64) {
        if !self.file_loaded {
            self.file_loaded = true;
            if now_secs.is_finite() {
                self.file_loaded_at = Some(now_secs);
            }
        }
    }

    pub fn note_started(&mut self, now_secs: f64) {
        if !now_secs.is_finite() {
            return;
        }
        // Only the first start of a load resets the clocks.
        // Engines re-emit playback-restart after seeks and
        // buffering; resetting on every one would defeat the
        // cumulative no-advance bound exactly when it matters
        // (a flapping stream restarting every cycle).
        if !self.started {
            self.started = true;
            self.last_advance_at = now_secs;
            self.advance_anchor = self.last_position;
            self.no_advance_accum_secs = 0.0;
            self.accum_last_at = now_secs;
        }
    }

    /// Advance the no-advance accumulator to `now_secs` under
    /// the current state. Only `Playing`/`Buffering` time counts:
    /// a user pause (or loading) is not a stall, and excluding it
    /// here is what lets resume get a fresh window without
    /// resetting the flap accounting on every state flap.
    fn accumulate(&mut self, now_secs: f64) {
        if matches!(
            self.state,
            ObservedState::Playing | ObservedState::Buffering
        ) && now_secs > self.accum_last_at
        {
            self.no_advance_accum_secs += now_secs - self.accum_last_at;
        }
        if now_secs > self.accum_last_at {
            self.accum_last_at = now_secs;
        }
    }

    /// Cumulative no-advance bound across Buffering+Playing:
    /// one full stall window plus one full frame window of zero
    /// credited advance. Continuous single-state watchdogs keep
    /// their own tighter thresholds; this only catches flapping
    /// that resets both of them.
    fn cumulative_no_advance_limit(&self) -> f64 {
        self.config.stall_timeout_secs + self.config.frame_progress_timeout_secs
    }

    /// Position report. Real advance — at least 0.25 s of
    /// *cumulative* movement from the anchor position at the
    /// last credited advance — resets the frame-progress
    /// watchdog and the cumulative no-advance accumulator.
    /// Comparing against the anchor (not the previous report)
    /// means frequent reports (10 Hz time-pos, slow playback
    /// speeds) still credit advance in 0.1 s steps, while
    /// ±0.1 s report jitter around a frozen position never
    /// reaches the threshold. A seek backwards also counts as
    /// liveness (the decoder responded). Recovery budget is
    /// per load and is never refilled by advance, so a flapping
    /// stream cannot loop forever by briefly recovering.
    pub fn note_position(&mut self, now_secs: f64, position_secs: f64) {
        if !now_secs.is_finite() || !position_secs.is_finite() || position_secs < 0.0 {
            return;
        }
        self.accumulate(now_secs);
        if (position_secs - self.advance_anchor).abs() >= 0.25 {
            self.last_advance_at = now_secs;
            self.advance_anchor = position_secs;
            self.no_advance_accum_secs = 0.0;
        }
        self.last_position = position_secs;
    }

    /// Track state transitions. Entering `Paused` starts the
    /// long-pause clock. Leaving `Paused` (to Playing or
    /// Buffering) clears the no-advance accounting: pause time
    /// is not stall time, and resume gets a fresh window.
    /// Buffering<->Playing transitions deliberately clear
    /// nothing — that is the flap the cumulative bound exists
    /// to catch.
    pub fn note_state(&mut self, now_secs: f64, state: ObservedState) {
        if !now_secs.is_finite() {
            return;
        }
        if state != self.state {
            self.accumulate(now_secs);
            let previous = self.state;
            self.state = state;
            self.state_since = now_secs;
            match state {
                ObservedState::Paused => {
                    self.paused_since = Some(now_secs);
                }
                ObservedState::Playing | ObservedState::Buffering => {
                    if previous == ObservedState::Paused {
                        self.paused_since = None;
                        self.last_advance_at = now_secs;
                        self.advance_anchor = self.last_position;
                        self.no_advance_accum_secs = 0.0;
                    } else if state == ObservedState::Playing
                        && previous != ObservedState::Buffering
                    {
                        // Fresh playing stretch from Loading/Idle/
                        // Ended/Error. From Buffering, the
                        // no-advance clocks carry over (flap).
                        self.paused_since = None;
                        self.last_advance_at = now_secs;
                        self.advance_anchor = self.last_position;
                        self.no_advance_accum_secs = 0.0;
                    }
                }
                _ => {
                    self.paused_since = None;
                }
            }
        }
    }

    /// A user seek the engine accepted. The seek target becomes
    /// the position recovery preserves, and every watchdog gets
    /// a fresh window from the seek: seeking into an unbuffered
    /// region (or seeking while already stalled/frozen) must not
    /// trip the stall/frame watchdog on the *pre-seek* clock and
    /// reconnect-seek back to the pre-seek position, silently
    /// cancelling the user's seek. If the seek never lands, the
    /// reconnect target is the user's target; if playback instead
    /// continues at the old position, its position reports
    /// re-anchor via [`Self::note_position`]. The recovery budget
    /// is not refilled — only the windows restart, so a seek into
    /// a dead region still gives up bounded. A seek while paused
    /// does not move the long-pause clock.
    pub fn note_seek(&mut self, now_secs: f64, target_secs: f64) {
        if !now_secs.is_finite() || !target_secs.is_finite() || target_secs < 0.0 {
            return;
        }
        self.state_since = now_secs;
        self.last_position = target_secs;
        self.advance_anchor = target_secs;
        self.last_advance_at = now_secs;
        self.no_advance_accum_secs = 0.0;
        self.accum_last_at = now_secs;
    }

    /// On resume from pause: `true` when the pause was long enough
    /// that the connection is presumed dead and the caller should
    /// exact-seek to the current position after resuming (SPI-03).
    /// Does not consume reconnect budget — it is prevention, and
    /// the seek target is the position the user already sees.
    pub fn resume_needs_reconnect(&self, now_secs: f64) -> bool {
        now_secs.is_finite()
            && matches!(self.paused_since, Some(since)
            if now_secs - since >= self.config.long_pause_reconnect_secs)
    }

    /// Evaluate watchdogs at `now_secs`. Returns at most one
    /// action; after an action fires, backoff suppresses the next
    /// until `next_action_at`, and the relevant watchdog clock is
    /// restarted so the retry gets a fair window.
    pub fn observe(&mut self, now_secs: f64) -> Option<RecoveryAction> {
        if !now_secs.is_finite() {
            return None;
        }
        self.accumulate(now_secs);
        if self.gave_up {
            return None;
        }
        // Hwdec verify deadline runs even during reconnect
        // backoff: it only marks honesty state, fires no action.
        if self.hwdec_verdict.is_none() && !self.hwdec_unverified {
            if let Some(since) = self.hwdec_unknown_since {
                if now_secs - since >= HWDEC_VERIFY_TIMEOUT_SECS {
                    self.hwdec_unverified = true;
                    self.hwdec_unknown_since = None;
                    if self.hwdec_notice.is_none() {
                        self.hwdec_notice =
                            Some("Could not confirm hardware decoding for this stream.");
                    }
                }
            }
        }
        if now_secs < self.next_action_at {
            return None;
        }
        match self.state {
            ObservedState::Loading => {
                let elapsed = now_secs - self.state_since;
                if self.started {
                    // Playback already started; a lagging
                    // Loading label is not a load failure.
                    None
                } else if self.file_loaded {
                    // Start window runs from file-loaded, not
                    // load start. Callers using the untimed
                    // `note_file_loaded` get stamped at the
                    // first tick that observes it (the player
                    // ticks in the same call that drains the
                    // event, so this is the event time there).
                    let loaded_at = *self.file_loaded_at.get_or_insert(now_secs);
                    if now_secs - loaded_at >= self.config.start_timeout_secs {
                        return Some(self.software_retry_or_give_up(
                            now_secs,
                            "Playback could not start for this stream. \
                             Try a different stream for this title.",
                        ));
                    }
                    None
                } else if elapsed >= self.config.load_timeout_secs {
                    Some(self.reconnect_or_give_up(
                        now_secs,
                        "The stream did not start loading. \
                         Check your connection, or try another stream.",
                    ))
                } else {
                    None
                }
            }
            ObservedState::Buffering => {
                if now_secs - self.state_since >= self.config.stall_timeout_secs
                    || self.no_advance_accum_secs >= self.cumulative_no_advance_limit()
                {
                    Some(self.reconnect_or_give_up(
                        now_secs,
                        "Playback stalled and could not recover. \
                         Try again, or pick another stream.",
                    ))
                } else {
                    None
                }
            }
            ObservedState::Playing => {
                // Continuous frozen Playing, or cumulative
                // zero-advance across a Buffering/Playing flap.
                // The continuous arm requires the whole frame
                // window inside this Playing stretch, so exiting
                // a long (but sub-stall) buffer does not fire
                // instantly before the first position report.
                let continuous_frozen = now_secs - self.state_since
                    >= self.config.frame_progress_timeout_secs
                    && now_secs - self.last_advance_at >= self.config.frame_progress_timeout_secs;
                if continuous_frozen
                    || self.no_advance_accum_secs >= self.cumulative_no_advance_limit()
                {
                    // Frozen picture while "playing": first suspect
                    // the connection (reconnect seek), then the
                    // hardware decoder (one software retry), then
                    // give up naming the failure (SPI-04).
                    if self.reconnects_used < self.config.max_reconnects
                        && !self.software_retry_used
                        && !self.already_software()
                        && self.reconnects_used >= 1
                    {
                        Some(self.software_retry_or_give_up(
                            now_secs,
                            "The picture froze and could not recover. \
                             Try a different stream for this title.",
                        ))
                    } else {
                        Some(self.reconnect_or_give_up(
                            now_secs,
                            "The picture froze and could not recover. \
                             Try a different stream for this title.",
                        ))
                    }
                } else {
                    None
                }
            }
            // Paused/Idle/Ended/Error never trip a watchdog: a user
            // pause is not a stall.
            _ => None,
        }
    }

    fn reconnect_or_give_up(&mut self, now_secs: f64, reason: &'static str) -> RecoveryAction {
        if self.reconnects_used >= self.config.max_reconnects {
            self.gave_up = true;
            return RecoveryAction::GiveUp {
                generation: self.generation,
                reason,
            };
        }
        self.reconnects_used += 1;
        let attempt = self.reconnects_used;
        self.next_action_at = now_secs + self.config.backoff(attempt);
        // Restart watchdog clocks so the retry gets a full window.
        self.state_since = now_secs;
        if self.file_loaded {
            self.file_loaded_at = Some(now_secs);
        }
        self.last_advance_at = now_secs;
        self.advance_anchor = self.last_position;
        self.no_advance_accum_secs = 0.0;
        self.accum_last_at = now_secs;
        RecoveryAction::ReconnectSeek {
            generation: self.generation,
            position_secs: self.last_position,
            attempt,
        }
    }

    fn software_retry_or_give_up(&mut self, now_secs: f64, reason: &'static str) -> RecoveryAction {
        if self.already_software() {
            // Ladder rung already spent by reality: the stream
            // is software-decoding, so `hwdec=no` would change
            // nothing. Give up naming the failure instead of
            // performing a fake fallback.
            self.gave_up = true;
            return RecoveryAction::GiveUp {
                generation: self.generation,
                reason,
            };
        }
        if self.software_retry_used {
            // One shot only — a second failure is a named error,
            // not a loop (SPI-04: warn, don't loop).
            self.gave_up = true;
            return RecoveryAction::GiveUp {
                generation: self.generation,
                reason,
            };
        }
        self.software_retry_used = true;
        if self.hwdec_notice.is_none() {
            self.hwdec_notice = Some(
                "Hardware decoding ran into trouble, so this stream was switched to software decoding. CPU use will be higher.",
            );
        }
        self.next_action_at = now_secs + self.config.backoff(1);
        self.state_since = now_secs;
        if self.file_loaded {
            self.file_loaded_at = Some(now_secs);
        }
        self.last_advance_at = now_secs;
        self.advance_anchor = self.last_position;
        self.no_advance_accum_secs = 0.0;
        self.accum_last_at = now_secs;
        RecoveryAction::SoftwareDecodeRetry {
            generation: self.generation,
            position_secs: self.last_position,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> RecoveryPolicy {
        RecoveryPolicy::default()
    }

    #[test]
    fn load_timeout_reconnects_then_gives_up_bounded() {
        let mut p = policy();
        let gen = p.begin_load(0.0, 120.0);
        assert!(p.observe(29.0).is_none());
        // Attempts 1..=3 with backoff 1/2/4 s and fresh 30 s windows.
        let mut now = 30.0;
        for attempt in 1..=3 {
            match p.observe(now) {
                Some(RecoveryAction::ReconnectSeek {
                    generation,
                    position_secs,
                    attempt: a,
                }) => {
                    assert_eq!(generation, gen);
                    assert_eq!(position_secs, 120.0);
                    assert_eq!(a, attempt);
                }
                other => panic!("attempt {attempt}: {other:?}"),
            }
            // Backoff suppresses immediate re-fire.
            assert!(p.observe(now + 0.5).is_none());
            now += 31.0;
        }
        match p.observe(now) {
            Some(RecoveryAction::GiveUp { generation, .. }) => assert_eq!(generation, gen),
            other => panic!("expected GiveUp, got {other:?}"),
        }
        // GiveUp is terminal for this load.
        assert!(p.observe(now + 1000.0).is_none());
        // A new load resets budget and generation.
        let gen2 = p.begin_load(now + 1000.0, 0.0);
        assert_ne!(gen2, gen);
        assert_eq!(p.reconnects_used(), 0);
    }

    #[test]
    fn file_loaded_but_never_started_is_one_shot_software_retry() {
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_file_loaded_at(0.0);
        assert!(p.observe(14.0).is_none());
        assert!(matches!(
            p.observe(15.0),
            Some(RecoveryAction::SoftwareDecodeRetry { .. })
        ));
        // Still not started after the retry window: give up, no loop.
        assert!(matches!(
            p.observe(31.0),
            Some(RecoveryAction::GiveUp { .. })
        ));
        assert!(p.software_retry_used());
    }

    #[test]
    fn buffering_stall_watchdog_and_pause_is_not_a_stall() {
        let mut p = policy();
        p.begin_load(0.0, 10.0);
        p.note_file_loaded_at(0.0);
        p.note_started(1.0);
        p.note_state(1.0, ObservedState::Playing);
        p.note_position(2.0, 11.0);
        p.note_state(3.0, ObservedState::Buffering);
        assert!(p.observe(17.9).is_none());
        assert!(matches!(
            p.observe(18.0),
            Some(RecoveryAction::ReconnectSeek {
                position_secs: 11.0,
                attempt: 1,
                ..
            })
        ));
        // Paused for an hour: no watchdog, but resume reconnects.
        p.note_state(20.0, ObservedState::Paused);
        assert!(p.observe(3600.0).is_none());
        assert!(p.resume_needs_reconnect(20.0 + 45.0));
        assert!(!p.resume_needs_reconnect(20.0 + 44.0));
    }

    #[test]
    fn frozen_playing_escalates_reconnect_then_software_then_give_up() {
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_file_loaded_at(0.0);
        p.note_started(0.0);
        p.note_state(0.0, ObservedState::Playing);
        p.note_position(1.0, 1.0);
        // Position keeps advancing: no action.
        for t in 2..20 {
            p.note_position(t as f64, t as f64);
            assert!(p.observe(t as f64).is_none());
        }
        // Frozen from t=19: reconnect at +10 s.
        assert!(matches!(
            p.observe(29.0),
            Some(RecoveryAction::ReconnectSeek { attempt: 1, .. })
        ));
        // Still frozen: software retry (one shot).
        assert!(matches!(
            p.observe(40.0),
            Some(RecoveryAction::SoftwareDecodeRetry { .. })
        ));
        // Still frozen: reconnects remain (2, 3), then give up.
        assert!(matches!(
            p.observe(51.0),
            Some(RecoveryAction::ReconnectSeek { attempt: 2, .. })
        ));
        assert!(matches!(
            p.observe(62.0),
            Some(RecoveryAction::ReconnectSeek { attempt: 3, .. })
        ));
        assert!(matches!(
            p.observe(73.0),
            Some(RecoveryAction::GiveUp { .. })
        ));
    }

    #[test]
    fn jitter_does_not_reset_frame_watchdog() {
        let mut p = policy();
        p.begin_load(0.0, 100.0);
        p.note_started(0.0);
        p.note_state(0.0, ObservedState::Playing);
        // ±0.1 s report jitter is not progress.
        for t in 1..10 {
            p.note_position(t as f64, 100.0 + if t % 2 == 0 { 0.1 } else { -0.1 });
        }
        assert!(p.observe(10.0).is_some());
    }

    #[test]
    fn hwdec_ladder_silent_software_warns_once_and_skips_fake_retry() {
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_file_loaded_at(0.0);
        // Silent fallback at 4K: notice queued once, no action.
        assert_eq!(
            p.note_hwdec_verdict(1.0, HwdecVerdict::SoftwareUnexpected),
            HwdecVerdict::SoftwareUnexpected
        );
        assert!(p.take_hwdec_notice().unwrap().contains("did not engage"));
        p.note_hwdec_verdict(2.0, HwdecVerdict::SoftwareUnexpected);
        assert_eq!(p.take_hwdec_notice(), None);
        // Never started: already software, so no fake hwdec=no
        // retry — straight to an honest GiveUp.
        assert!(matches!(
            p.observe(15.0),
            Some(RecoveryAction::GiveUp { .. })
        ));
        assert!(!p.software_retry_used());
    }

    #[test]
    fn hwdec_ladder_frozen_already_software_uses_reconnects_only() {
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_file_loaded_at(0.0);
        p.note_started(0.0);
        p.note_hwdec_verdict(0.0, HwdecVerdict::SoftwareExpected);
        p.note_state(0.0, ObservedState::Playing);
        p.note_position(1.0, 1.0);
        for (now, attempt) in [(11.0, 1), (22.0, 2), (33.0, 3)] {
            assert!(matches!(
                p.observe(now),
                Some(RecoveryAction::ReconnectSeek { attempt: a, .. }) if a == attempt
            ));
        }
        assert!(matches!(
            p.observe(44.0),
            Some(RecoveryAction::GiveUp { .. })
        ));
        assert!(!p.software_retry_used());
    }

    #[test]
    fn hwdec_ladder_hardware_confirmed_then_one_shot_retry_reinterprets() {
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_file_loaded_at(0.0);
        assert_eq!(
            p.note_hwdec_verdict(1.0, HwdecVerdict::Hardware),
            HwdecVerdict::Hardware
        );
        // Transient unknown does not erase the known verdict.
        assert_eq!(
            p.note_hwdec_verdict(2.0, HwdecVerdict::Unknown),
            HwdecVerdict::Hardware
        );
        assert!(!p.hwdec_unverified());
        // Start failure spends the one software retry + notice.
        assert!(matches!(
            p.observe(15.0),
            Some(RecoveryAction::SoftwareDecodeRetry { .. })
        ));
        assert!(p
            .take_hwdec_notice()
            .unwrap()
            .contains("switched to software"));
        // Post-retry software report is expected, not re-warned.
        assert_eq!(
            p.note_hwdec_verdict(16.0, HwdecVerdict::SoftwareUnexpected),
            HwdecVerdict::SoftwareExpected
        );
        assert_eq!(p.take_hwdec_notice(), None);
        // Second start failure: budget spent, give up.
        assert!(matches!(
            p.observe(31.0),
            Some(RecoveryAction::GiveUp { .. })
        ));
    }

    #[test]
    fn hwdec_ladder_unreported_becomes_unverified_not_hardware() {
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_file_loaded_at(0.0);
        p.note_started(0.0);
        p.note_state(0.0, ObservedState::Playing);
        p.note_position(1.0, 1.0);
        assert_eq!(
            p.note_hwdec_verdict(1.0, HwdecVerdict::Unknown),
            HwdecVerdict::Unknown
        );
        p.note_position(5.0, 5.0);
        assert!(p.observe(10.9).is_none());
        assert!(!p.hwdec_unverified());
        p.note_position(11.0, 11.0);
        assert!(p.observe(11.0).is_none(), "deadline fires no retry");
        assert!(p.hwdec_unverified());
        assert_eq!(p.hwdec_verdict(), HwdecVerdict::Unknown);
        assert!(p.take_hwdec_notice().unwrap().contains("Could not confirm"));
        assert_eq!(p.take_hwdec_notice(), None);
        // A late real report clears unverified.
        p.note_hwdec_verdict(12.0, HwdecVerdict::Hardware);
        assert!(!p.hwdec_unverified());
        // New load resets ladder state.
        p.begin_load(20.0, 0.0);
        assert_eq!(p.hwdec_verdict(), HwdecVerdict::Unknown);
        assert!(!p.hwdec_unverified());
        assert_eq!(p.take_hwdec_notice(), None);
    }

    #[test]
    fn cumulative_advance_10hz_reports_never_trips_frame_watchdog() {
        // P0: position reports faster than 4 Hz step <0.25 s each;
        // cumulative advance must still credit the watchdog.
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_file_loaded_at(0.0);
        p.note_started(0.0);
        p.note_state(0.0, ObservedState::Playing);
        for i in 1..=600 {
            let t = i as f64 / 10.0;
            p.note_position(t, t);
            assert!(
                p.observe(t).is_none(),
                "healthy 10 Hz playback fired at {t}"
            );
        }
    }

    #[test]
    fn cumulative_advance_slow_speed_never_trips_frame_watchdog() {
        // 0.5x at 2 Hz reports: step 0.24 s < 0.25 s threshold.
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_file_loaded_at(0.0);
        p.note_started(0.0);
        p.note_state(0.0, ObservedState::Playing);
        for i in 1..=120 {
            let t = i as f64 / 2.0;
            p.note_position(t, t * 0.48);
            assert!(p.observe(t).is_none(), "healthy 0.5x playback fired at {t}");
        }
    }

    #[test]
    fn buffering_playing_flap_zero_progress_eventually_gives_up() {
        // P1: 14 s Buffering / 1 s Playing, position pinned, trips
        // neither continuous watchdog; cumulative no-advance must
        // spend the bounded budget instead of looping forever.
        let mut p = policy();
        p.begin_load(0.0, 100.0);
        p.note_file_loaded_at(0.0);
        p.note_started(0.0);
        p.note_state(0.0, ObservedState::Playing);
        p.note_position(0.0, 100.0);
        let mut actions = Vec::new();
        let mut t = 0.0;
        for _ in 0..10 {
            p.note_state(t, ObservedState::Buffering);
            if let Some(a) = p.observe(t + 14.0) {
                actions.push(a);
            }
            p.note_state(t + 14.0, ObservedState::Playing);
            if let Some(a) = p.observe(t + 15.0) {
                actions.push(a);
            }
            t += 15.0;
        }
        assert!(
            matches!(actions.last(), Some(RecoveryAction::GiveUp { .. })),
            "150 s zero-progress flap must end in GiveUp, got {actions:?}"
        );
    }

    #[test]
    fn flap_with_playback_restart_each_cycle_still_gives_up() {
        // mpv re-emits playback-restart when buffering ends;
        // that must not reset the cumulative accounting.
        let mut p = policy();
        p.begin_load(0.0, 100.0);
        p.note_file_loaded_at(0.0);
        p.note_started(0.0);
        p.note_state(0.0, ObservedState::Playing);
        p.note_position(0.0, 100.0);
        let mut actions = Vec::new();
        let mut t = 0.0;
        for _ in 0..10 {
            p.note_state(t, ObservedState::Buffering);
            if let Some(a) = p.observe(t + 14.0) {
                actions.push(a);
            }
            p.note_started(t + 14.0);
            p.note_state(t + 14.0, ObservedState::Playing);
            if let Some(a) = p.observe(t + 15.0) {
                actions.push(a);
            }
            t += 15.0;
        }
        assert!(
            matches!(actions.last(), Some(RecoveryAction::GiveUp { .. })),
            "flap with restarts produced {actions:?}"
        );
    }

    #[test]
    fn long_buffer_then_resume_gets_fresh_frame_window() {
        // Buffering just under the stall timeout, then Playing:
        // no instant frame-watchdog fire on resume, but a picture
        // still frozen 10 s into the Playing stretch does fire.
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_file_loaded_at(0.0);
        p.note_started(0.0);
        p.note_state(0.0, ObservedState::Playing);
        p.note_position(5.0, 5.0);
        p.note_state(5.0, ObservedState::Buffering);
        assert!(p.observe(19.0).is_none());
        p.note_state(19.0, ObservedState::Playing);
        assert!(p.observe(19.0).is_none(), "instant fire on buffer exit");
        assert!(p.observe(28.9).is_none());
        assert!(matches!(
            p.observe(29.0),
            Some(RecoveryAction::ReconnectSeek { attempt: 1, .. })
        ));
    }

    #[test]
    fn pause_time_does_not_count_toward_no_advance() {
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_file_loaded_at(0.0);
        p.note_started(0.0);
        p.note_state(0.0, ObservedState::Playing);
        p.note_position(0.0, 0.0);
        p.note_state(9.0, ObservedState::Paused);
        assert!(p.observe(1000.0).is_none());
        p.note_state(1000.0, ObservedState::Playing);
        assert!(p.observe(1009.0).is_none());
        assert!(p.observe(1010.0).is_some());
    }

    #[test]
    fn rebase_epoch_shifts_clocks_without_counting_the_gap() {
        // P3-10: load stamped at the stale 0, first real tick
        // at a large epoch: watchdogs measure from the tick.
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_hwdec_verdict(0.0, HwdecVerdict::Unknown);
        p.rebase_epoch(100_000.0);
        assert!(p.observe(100_000.0).is_none());
        assert!(!p.hwdec_unverified());
        assert!(p.observe(100_029.0).is_none());
        assert!(p.hwdec_unverified(), "verify deadline shifted too");
        assert!(matches!(
            p.observe(100_030.0),
            Some(RecoveryAction::ReconnectSeek { attempt: 1, .. })
        ));
        // Non-positive / non-finite deltas never move clocks.
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.rebase_epoch(-5.0);
        p.rebase_epoch(f64::NAN);
        assert!(p.observe(29.0).is_none());
        assert!(p.observe(30.0).is_some());
    }

    #[test]
    fn hwdec_notice_peek_does_not_consume() {
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_hwdec_verdict(0.0, HwdecVerdict::SoftwareUnexpected);
        assert!(p.hwdec_notice().unwrap().contains("did not engage"));
        assert!(p.hwdec_notice().is_some());
        assert!(p.take_hwdec_notice().is_some());
        assert_eq!(p.hwdec_notice(), None);
    }
    #[test]
    fn slow_open_does_not_eat_the_start_window() {
        // File takes 20 s to open (inside the 30 s load window),
        // then never starts: the 15 s start window runs from
        // file-loaded, so no instant software retry at t=20 and
        // give-up only after the retry's own full window.
        let mut p = policy();
        p.begin_load(0.0, 42.0);
        assert!(p.observe(19.0).is_none());
        p.note_file_loaded(); // untimed: stamped at next tick
        assert!(p.observe(20.0).is_none(), "instant fire on slow open");
        assert!(p.observe(34.9).is_none());
        match p.observe(35.0) {
            Some(RecoveryAction::SoftwareDecodeRetry { position_secs, .. }) => {
                assert_eq!(position_secs, 42.0, "position preserved");
            }
            other => panic!("expected software retry, got {other:?}"),
        }
        assert!(p.observe(49.9).is_none());
        assert!(matches!(
            p.observe(50.0),
            Some(RecoveryAction::GiveUp { .. })
        ));
        // Timed report: first stamp wins, duplicates do not
        // extend the window.
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_file_loaded_at(20.0);
        p.note_file_loaded_at(29.0);
        assert!(p.observe(34.9).is_none());
        assert!(p.observe(35.0).is_some());
    }

    #[test]
    fn started_playback_is_not_a_load_failure() {
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_file_loaded_at(0.0);
        p.note_started(1.0);
        // State label still Loading (lagging UI): no watchdog.
        assert!(p.observe(1000.0).is_none());
    }

    #[test]
    fn hostile_config_and_inputs_stay_bounded_and_finite() {
        // Caller config cannot unbound recovery or disable a
        // watchdog with inf/NaN/huge values.
        let mut p = RecoveryPolicy::new(WatchdogConfig {
            load_timeout_secs: f64::INFINITY,
            start_timeout_secs: f64::NAN,
            stall_timeout_secs: -1.0,
            frame_progress_timeout_secs: 1e9,
            long_pause_reconnect_secs: f64::INFINITY,
            max_reconnects: u32::MAX,
            backoff_base_secs: f64::INFINITY,
            backoff_cap_secs: 1e9,
        });
        p.begin_load(0.0, f64::INFINITY);
        let mut actions = Vec::new();
        for t in [30.0, 61.0, 92.0, 123.0, 10_000.0] {
            if let Some(a) = p.observe(t) {
                actions.push(a);
            }
        }
        assert_eq!(actions.len(), 4, "3 reconnects + give up: {actions:?}");
        assert!(matches!(actions[3], RecoveryAction::GiveUp { .. }));
        for a in &actions[..3] {
            match a {
                RecoveryAction::ReconnectSeek { position_secs, .. } => {
                    assert_eq!(*position_secs, 0.0, "inf resume sanitized")
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(p.reconnects_used(), MAX_RECONNECTS_PER_LOAD);
        // Non-finite clocks/positions poison nothing.
        let mut p = policy();
        p.begin_load(f64::NAN, f64::NAN);
        p.note_position(f64::INFINITY, 500.0);
        p.note_state(f64::NAN, ObservedState::Playing);
        assert!(p.observe(f64::INFINITY).is_none());
        assert!(p.observe(29.0).is_none());
        match p.observe(30.0) {
            Some(RecoveryAction::ReconnectSeek { position_secs, .. }) => {
                assert_eq!(position_secs, 0.0)
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn software_retry_notice_is_plain_single_spaced() {
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_file_loaded_at(0.0);
        assert!(p.observe(15.0).is_some());
        let notice = p.take_hwdec_notice().unwrap();
        assert!(!notice.contains("  "), "{notice}");
    }

    #[test]
    fn seek_into_stall_gets_fresh_window_and_preserves_target() {
        // Buffering stall at 100 s; at 14 s (1 s before the
        // stall watchdog) the user seeks to 1800 s into an
        // unbuffered region. The pre-seek clock must not fire
        // and reconnect back to 100, cancelling the seek.
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_file_loaded_at(0.0);
        p.note_started(0.0);
        p.note_state(0.0, ObservedState::Playing);
        p.note_position(1.0, 100.0);
        p.note_state(1.0, ObservedState::Buffering);
        p.note_seek(15.0, 1800.0);
        assert!(p.observe(16.0).is_none(), "pre-seek stall clock fired");
        assert!(p.observe(29.9).is_none());
        // Still stalled a full window after the seek: reconnect
        // preserves the user's target, budget not refilled.
        match p.observe(30.0) {
            Some(RecoveryAction::ReconnectSeek {
                position_secs,
                attempt,
                ..
            }) => {
                assert_eq!(position_secs, 1800.0);
                assert_eq!(attempt, 1);
            }
            other => panic!("expected reconnect to seek target, got {other:?}"),
        }
        // Frozen Playing, then seek: fresh frame window too.
        let mut p = policy();
        p.begin_load(0.0, 0.0);
        p.note_started(0.0);
        p.note_state(0.0, ObservedState::Playing);
        p.note_position(1.0, 50.0);
        p.note_seek(9.0, 900.0);
        assert!(p.observe(11.0).is_none(), "pre-seek freeze clock fired");
        match p.observe(19.0) {
            Some(RecoveryAction::ReconnectSeek { position_secs, .. }) => {
                assert_eq!(position_secs, 900.0)
            }
            other => panic!("expected reconnect to seek target, got {other:?}"),
        }
        // Hostile seek values poison nothing.
        p.note_seek(f64::NAN, f64::INFINITY);
        p.note_seek(20.0, -1.0);
        assert!(p.observe(28.9).is_none());
    }
}
