//! The engine boundary: everything the state machine needs from a
//! playback engine, and nothing UI- or platform-specific.
//!
//! Commands go in, [`EngineEvent`]s come out. The state machine
//! never assumes a command took effect: `Playing` is entered only
//! when the engine reports [`EngineEvent::PlaybackStarted`], pause
//! only on [`EngineEvent::Paused`], and so on (swarm 02 §1.5,
//! engine-confirmed state).
//!
//! Implementations: [`FakeEngine`] (tests, UI development),
//! [`UnavailableEngine`] (missing/incompatible libmpv — the app
//! keeps working, playback reports a graceful error), and, behind
//! the `libmpv` cargo feature, the real dynamically-loaded libmpv
//! engine.

use std::collections::VecDeque;
use std::fmt;
use std::path::Path;

use crate::compat::sanitize_hwdec_current;
use crate::encoding::SubtitleEncoding;
use crate::errors::UnavailableCause;
use crate::gate::GatedStream;
use crate::tracks::{sanitize_track_list, TrackInfo, TrackKind};

/// An event reported by the engine. Positions/durations are seconds.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    /// The file was opened and its duration is known. This alone
    /// does **not** mean playback started.
    FileLoaded { duration_secs: f64 },
    /// Playback actually started (mpv `playback-restart` / first
    /// frame). The only event that may move the player to `Playing`.
    PlaybackStarted,
    /// Periodic position report (mpv `time-pos`).
    Position {
        position_secs: f64,
        duration_secs: f64,
    },
    /// The engine confirmed pause.
    Paused,
    /// The engine confirmed resume.
    Resumed,
    /// Playback stalled for buffering. `percent` is `Some` only
    /// when the engine reports a real cache percentage.
    Buffering { percent: Option<f64> },
    /// Buffering finished; playback continues (or stays paused if it
    /// was paused when the stall began).
    BufferingEnded,
    /// A seek completed at the given position.
    Seeked { position_secs: f64 },
    /// The in-file track list changed (mpv `track-list`):
    /// file loaded, external subtitle added, or a selection
    /// changed the `selected` flags. Already sanitized/capped
    /// (see `tracks::parse_track_list`). The state machine
    /// adopts it and re-resolves stored preferences as one
    /// transaction — a subtitle-only preference never touches
    /// the audio selection (SPI-07).
    TracksChanged(Vec<TrackInfo>),
    /// mpv `hwdec-current` reported: `Some("d3d11va")` etc. for
    /// hardware decode, `Some("no")` for software, `None` when
    /// the engine has not reported / it became unavailable.
    /// Feed to `compat::verify_hwdec`; never guess from the
    /// requested value alone (SPI-05).
    HwdecCurrentChanged(Option<String>),
    /// End of file reached.
    Ended,
    /// The engine failed. The message must never contain a stream
    /// URL or header value; engines are responsible for redaction.
    Error(String),
    /// The engine shut down.
    Shutdown,
}

/// Why an engine command failed. Messages must never contain a
/// stream URL or header value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// No engine is available (DLL missing/incompatible, platform
    /// unsupported). The rest of the app is unaffected.
    Unavailable(String),
    /// The engine rejected or failed the command.
    CommandFailed(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(reason) => write!(f, "playback engine unavailable: {reason}"),
            Self::CommandFailed(reason) => write!(f, "playback command failed: {reason}"),
        }
    }
}

impl std::error::Error for EngineError {}

/// Bound on events drained by the default
/// [`MpvEngine::discard_pending_events`]. Well above every
/// bounded queue in this crate (fake 4096, threaded 512+512),
/// so a legitimately queued backlog is fully discarded while
/// a flooding engine still cannot hang a load forever.
pub const MAX_DISCARD_EVENTS_PER_LOAD: usize = 8192;

/// A playback engine. All methods are called from the player's
/// owning thread only; implementations need not be `Sync`.
///
/// Command `Ok` means accepted/queued, not applied: state is
/// engine-confirmed via [`EngineEvent`]s. The threaded handle
/// queues latency-tolerant commands (pause/resume/seek/volume/
/// mute/speed/delays/stop) without blocking the caller and
/// surfaces a later failure via
/// `ThreadedEngine::take_command_error`; load and track
/// selection stay synchronous because their callers act on the
/// result (P1-3).
pub trait MpvEngine {
    /// Start loading a gated stream at `resume_secs`. Returning
    /// `Ok` means the command was accepted, **not** that playback
    /// started — wait for [`EngineEvent::PlaybackStarted`].
    ///
    /// Cross-load hygiene is part of this contract, because the
    /// engine (mpv) retains properties across `loadfile`:
    /// implementations must discard pending events from the
    /// previous file, clear any retained pause (`pause=no` —
    /// a new title must not start paused while the UI says
    /// Playing), and restore the configured hardware-decode
    /// setting (a one-shot `hwdec=no` software retry is per
    /// load, never inherited by the next title). On failure the
    /// previous file must not keep playing behind the error:
    /// stop it best-effort before returning `Err`.
    ///
    /// Event order for the new file follows mpv:
    /// [`EngineEvent::FileLoaded`] precedes `PlaybackStarted`,
    /// `Position`, `Paused`, `TracksChanged`, and `Ended` for
    /// that file; only `Error`/`Shutdown` (and the decoder
    /// property `HwdecCurrentChanged`) may precede it. The
    /// player thread relies on this to drop previous-file
    /// events generated during loadfile replace (P0-1): an
    /// `Ended` arriving before the new `FileLoaded` is treated
    /// as the old file's, never the new title's.
    fn load(&mut self, source: &GatedStream, resume_secs: f64) -> Result<(), EngineError>;
    fn pause(&mut self) -> Result<(), EngineError>;
    fn resume(&mut self) -> Result<(), EngineError>;
    fn seek_to(&mut self, position_secs: f64) -> Result<(), EngineError>;
    /// Volume on mpv's 0–100 scale (already validated).
    fn set_volume(&mut self, volume: f64) -> Result<(), EngineError>;
    fn set_muted(&mut self, muted: bool) -> Result<(), EngineError>;
    /// Playback speed multiplier (already validated).
    fn set_speed(&mut self, speed: f64) -> Result<(), EngineError>;
    /// Add an external subtitle from a local file the app fetched
    /// through the hardened client. Engines never fetch subtitle
    /// URLs themselves.
    fn add_subtitle_file(&mut self, path: &Path) -> Result<(), EngineError>;
    /// Add an external subtitle with its language and title, so
    /// the track the engine reports back carries both. Fetched
    /// subtitles land in cache files (`<sha256>.srt`) whose
    /// names declare neither, so callers that know the real
    /// lang/title (addon/provider metadata — untrusted;
    /// engines sanitize and bound it, and a malformed lang is
    /// dropped, never fatal) must use this variant or the
    /// track is unlabelled and language matching cannot see
    /// it. Default: the plain add — older engines keep
    /// compiling and still load the subtitle unlabelled
    /// rather than not at all. **Wrapper engines must forward
    /// this override** (like `discard_pending_events`): a
    /// wrapper falling back to the default silently strips
    /// the metadata for everything behind it.
    fn add_subtitle_file_with_metadata(
        &mut self,
        path: &Path,
        _lang: Option<&str>,
        _title: Option<&str>,
    ) -> Result<(), EngineError> {
        self.add_subtitle_file(path)
    }
    /// Set mpv `sub-codepage` for the next external subtitle
    /// add (cp1256 Arabic etc.; `Unknown` = `auto`). Must be
    /// issued *before* `add_subtitle_file*`: libass decodes at
    /// add time, so setting it afterwards cannot repair
    /// mojibake already rendered. Default: unsupported, so
    /// older engines keep compiling and callers learn the
    /// codepage did not land instead of assuming it did.
    /// **Wrapper engines must forward this override**, like
    /// `add_subtitle_file_with_metadata`.
    fn set_subtitle_codepage(&mut self, _encoding: SubtitleEncoding) -> Result<(), EngineError> {
        Err(EngineError::CommandFailed(
            "subtitle codepage is not supported by this engine".to_owned(),
        ))
    }
    /// Select an audio track by engine id, or `None` for off.
    /// Default: unsupported (older engines keep compiling).
    fn select_audio_track(&mut self, _id: Option<i64>) -> Result<(), EngineError> {
        Err(EngineError::CommandFailed(
            "audio track selection is not supported by this engine".to_owned(),
        ))
    }
    /// Select a subtitle track by engine id, or `None` for off.
    /// Must never disturb the audio selection (SPI-07).
    fn select_subtitle_track(&mut self, _id: Option<i64>) -> Result<(), EngineError> {
        Err(EngineError::CommandFailed(
            "subtitle track selection is not supported by this engine".to_owned(),
        ))
    }
    /// Subtitle delay in seconds (already clamped, ±60).
    fn set_sub_delay(&mut self, _delay_secs: f64) -> Result<(), EngineError> {
        Err(EngineError::CommandFailed(
            "subtitle delay is not supported by this engine".to_owned(),
        ))
    }
    fn set_sub_scale(&mut self, _scale: f64) -> Result<(), EngineError> {
        Err(EngineError::CommandFailed(
            "subtitle size is unsupported".into(),
        ))
    }
    /// Subtitle speed correction factor (already clamped).
    fn set_sub_speed(&mut self, _speed: f64) -> Result<(), EngineError> {
        Err(EngineError::CommandFailed(
            "subtitle speed is not supported by this engine".to_owned(),
        ))
    }
    /// Audio delay in seconds (already clamped, ±2; positive =
    /// audio later).
    fn set_audio_delay(&mut self, _delay_secs: f64) -> Result<(), EngineError> {
        Err(EngineError::CommandFailed(
            "audio delay is not supported by this engine".to_owned(),
        ))
    }
    /// One-shot software-decode fallback (`hwdec=no`) for the
    /// frame-progress watchdog (SPI-04). Engines that cannot do
    /// this return an error and the watchdog gives up honestly.
    fn set_software_decode(&mut self) -> Result<(), EngineError> {
        Err(EngineError::CommandFailed(
            "software-decode fallback is not supported by this engine".to_owned(),
        ))
    }
    fn stop(&mut self) -> Result<(), EngineError>;
    fn shutdown(&mut self) -> Result<(), EngineError>;
    /// Drain one pending event, if any. Non-blocking.
    fn poll_event(&mut self) -> Option<EngineEvent>;

    /// Discard every pending event without applying it. Called
    /// before a new load so stale events from the previous
    /// title (Ended/Position/Error/Paused queued but not yet
    /// polled) cannot be applied to the next title. The
    /// default drains via [`MpvEngine::poll_event`], bounded
    /// so a flooding engine cannot hang the load; engines with
    /// an internal queue should override and clear it directly.
    /// **Wrapper engines must forward this override**: a
    /// wrapper that falls back to the default only drains its
    /// own outer queue and leaves inner/thread-held events to
    /// leak into the next title (P0-1). `ThreadedEngine`
    /// implements it as an on-thread generation bump + seal.
    fn discard_pending_events(&mut self) {
        for _ in 0..MAX_DISCARD_EVENTS_PER_LOAD {
            if self.poll_event().is_none() {
                break;
            }
        }
    }

    /// Last engine-reported track list for the current file
    /// (sanitized, capped). Empty when the engine has not
    /// reported one — never fabricated. Changes are also pushed
    /// as [`EngineEvent::TracksChanged`]; this readback exists
    /// for snapshot consumers (player thread, diagnostics).
    fn track_list(&self) -> &[TrackInfo] {
        &[]
    }

    /// Last engine-reported `hwdec-current`, sanitized
    /// (`Some("no")` = software decode, `None` = not reported).
    /// Changes are also pushed as
    /// [`EngineEvent::HwdecCurrentChanged`].
    fn hwdec_current(&self) -> Option<&str> {
        None
    }
}

/// Boxed engines are engines: the factory
/// (`load_default_or_unavailable`) and the player thread hand
/// around `Box<dyn MpvEngine + Send>` without a wrapper enum.
impl<T: MpvEngine + ?Sized> MpvEngine for Box<T> {
    fn load(&mut self, source: &GatedStream, resume_secs: f64) -> Result<(), EngineError> {
        (**self).load(source, resume_secs)
    }
    fn pause(&mut self) -> Result<(), EngineError> {
        (**self).pause()
    }
    fn resume(&mut self) -> Result<(), EngineError> {
        (**self).resume()
    }
    fn seek_to(&mut self, position_secs: f64) -> Result<(), EngineError> {
        (**self).seek_to(position_secs)
    }
    fn set_volume(&mut self, volume: f64) -> Result<(), EngineError> {
        (**self).set_volume(volume)
    }
    fn set_muted(&mut self, muted: bool) -> Result<(), EngineError> {
        (**self).set_muted(muted)
    }
    fn set_speed(&mut self, speed: f64) -> Result<(), EngineError> {
        (**self).set_speed(speed)
    }
    fn add_subtitle_file(&mut self, path: &Path) -> Result<(), EngineError> {
        (**self).add_subtitle_file(path)
    }
    fn add_subtitle_file_with_metadata(
        &mut self,
        path: &Path,
        lang: Option<&str>,
        title: Option<&str>,
    ) -> Result<(), EngineError> {
        (**self).add_subtitle_file_with_metadata(path, lang, title)
    }
    fn set_subtitle_codepage(&mut self, encoding: SubtitleEncoding) -> Result<(), EngineError> {
        (**self).set_subtitle_codepage(encoding)
    }
    fn select_audio_track(&mut self, id: Option<i64>) -> Result<(), EngineError> {
        (**self).select_audio_track(id)
    }
    fn select_subtitle_track(&mut self, id: Option<i64>) -> Result<(), EngineError> {
        (**self).select_subtitle_track(id)
    }
    fn set_sub_delay(&mut self, delay_secs: f64) -> Result<(), EngineError> {
        (**self).set_sub_delay(delay_secs)
    }
    fn set_sub_scale(&mut self, scale: f64) -> Result<(), EngineError> {
        (**self).set_sub_scale(scale)
    }
    fn set_sub_speed(&mut self, speed: f64) -> Result<(), EngineError> {
        (**self).set_sub_speed(speed)
    }
    fn set_audio_delay(&mut self, delay_secs: f64) -> Result<(), EngineError> {
        (**self).set_audio_delay(delay_secs)
    }
    fn set_software_decode(&mut self) -> Result<(), EngineError> {
        (**self).set_software_decode()
    }
    fn stop(&mut self) -> Result<(), EngineError> {
        (**self).stop()
    }
    fn shutdown(&mut self) -> Result<(), EngineError> {
        (**self).shutdown()
    }
    fn poll_event(&mut self) -> Option<EngineEvent> {
        (**self).poll_event()
    }
    fn discard_pending_events(&mut self) {
        (**self).discard_pending_events()
    }
    fn track_list(&self) -> &[TrackInfo] {
        (**self).track_list()
    }
    fn hwdec_current(&self) -> Option<&str> {
        (**self).hwdec_current()
    }
}

/// An engine that is never available: the graceful state when
/// libmpv is missing, incompatible, or not built in. Every command
/// fails with [`EngineError::Unavailable`]; the player surfaces
/// that as its `Error` state and the rest of the app keeps working.
#[derive(Debug, Clone)]
pub struct UnavailableEngine {
    reason: String,
}

impl UnavailableEngine {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }

    /// Construct with a classified cause so the UI can show the
    /// right plain-language message (missing DLL vs incompatible
    /// DLL vs not built in — see `errors`).
    pub fn with_cause(cause: UnavailableCause, detail: &str) -> Self {
        Self {
            reason: cause.reason(detail),
        }
    }

    pub fn cause(&self) -> UnavailableCause {
        crate::errors::classify_engine_error(&EngineError::Unavailable(self.reason.clone()))
            .unavailable_cause()
            .unwrap_or(UnavailableCause::Other)
    }

    fn unavailable<T>(&self) -> Result<T, EngineError> {
        Err(EngineError::Unavailable(self.reason.clone()))
    }
}

impl MpvEngine for UnavailableEngine {
    fn load(&mut self, _source: &GatedStream, _resume_secs: f64) -> Result<(), EngineError> {
        self.unavailable()
    }
    fn pause(&mut self) -> Result<(), EngineError> {
        self.unavailable()
    }
    fn resume(&mut self) -> Result<(), EngineError> {
        self.unavailable()
    }
    fn seek_to(&mut self, _position_secs: f64) -> Result<(), EngineError> {
        self.unavailable()
    }
    // Volume/mute/speed are app-level settings: accepting them
    // (no-op) lets the UI keep the user's values for when a real
    // engine arrives, instead of erroring on every slider move
    // while the DLL is absent. Playback commands still fail.
    fn set_volume(&mut self, _volume: f64) -> Result<(), EngineError> {
        Ok(())
    }
    fn set_muted(&mut self, _muted: bool) -> Result<(), EngineError> {
        Ok(())
    }
    fn set_speed(&mut self, _speed: f64) -> Result<(), EngineError> {
        Ok(())
    }
    fn add_subtitle_file(&mut self, _path: &Path) -> Result<(), EngineError> {
        self.unavailable()
    }
    fn add_subtitle_file_with_metadata(
        &mut self,
        _path: &Path,
        _lang: Option<&str>,
        _title: Option<&str>,
    ) -> Result<(), EngineError> {
        self.unavailable()
    }
    // Track/sync/decode commands fail as Unavailable (with the
    // classified cause), not as a generic "unsupported": the
    // reason there is no audio track to select is that there is
    // no engine, and the UI copy should say so.
    fn set_subtitle_codepage(&mut self, _encoding: SubtitleEncoding) -> Result<(), EngineError> {
        self.unavailable()
    }
    fn select_audio_track(&mut self, _id: Option<i64>) -> Result<(), EngineError> {
        self.unavailable()
    }
    fn select_subtitle_track(&mut self, _id: Option<i64>) -> Result<(), EngineError> {
        self.unavailable()
    }
    fn set_sub_delay(&mut self, _delay_secs: f64) -> Result<(), EngineError> {
        self.unavailable()
    }
    fn set_sub_speed(&mut self, _speed: f64) -> Result<(), EngineError> {
        self.unavailable()
    }
    fn set_audio_delay(&mut self, _delay_secs: f64) -> Result<(), EngineError> {
        self.unavailable()
    }
    fn set_software_decode(&mut self) -> Result<(), EngineError> {
        self.unavailable()
    }
    fn stop(&mut self) -> Result<(), EngineError> {
        // Stopping an unavailable engine is a no-op success so the
        // UI can always leave the player cleanly.
        Ok(())
    }
    fn shutdown(&mut self) -> Result<(), EngineError> {
        Ok(())
    }
    fn poll_event(&mut self) -> Option<EngineEvent> {
        None
    }
}

/// A command recorded by [`FakeEngine`]. Loads record only the host
/// and header names — never the URL or header values.
#[derive(Debug, Clone, PartialEq)]
pub enum FakeCommand {
    Load {
        host: Option<String>,
        header_names: Vec<String>,
        resume_secs: f64,
    },
    Pause,
    Resume,
    SeekTo(f64),
    SetVolume(f64),
    SetMuted(bool),
    SetSpeed(f64),
    AddSubtitleFile {
        /// File name only, never the full path.
        file_name: String,
        /// Exactly as handed to
        /// `add_subtitle_file_with_metadata` (`None`/`None`
        /// for the plain add); the fake does not sanitize —
        /// that is the real engine's job, tested there.
        lang: Option<String>,
        title: Option<String>,
    },
    SelectAudioTrack(Option<i64>),
    SelectSubtitleTrack(Option<i64>),
    SetSubDelay(f64),
    SetSubSpeed(f64),
    SetAudioDelay(f64),
    /// mpv codepage name (`cp1256`, `auto`, …).
    SetSubtitleCodepage(String),
    SetSoftwareDecode,
    Stop,
    Shutdown,
}

/// Deterministic in-memory engine for tests and UI development.
/// Commands are recorded; events are whatever the test queues with
/// [`FakeEngine::push_event`]. It never auto-confirms playback, so
/// engine-confirmed state transitions are exercised honestly.
/// Long-running bounds for the fake: a multi-hour session (or a
/// UI test loop) must not grow these without limit.
pub const MAX_FAKE_COMMANDS: usize = 1024;
pub const MAX_FAKE_EVENTS: usize = 4096;

#[derive(Debug, Default)]
pub struct FakeEngine {
    pub commands: Vec<FakeCommand>,
    events: VecDeque<EngineEvent>,
    fail_next_load: Option<EngineError>,
    fail_next_command: Option<EngineError>,
    /// Commands dropped by the cap (oldest first).
    pub dropped_commands: usize,
    /// Mock readback state (labelled fake: set by tests via
    /// [`FakeEngine::set_track_list`] /
    /// [`FakeEngine::set_hwdec_current`], never by real decoding).
    tracks: Vec<TrackInfo>,
    hwdec_current: Option<String>,
    /// Mock retained mpv properties: `pause` and `hwdec=no`
    /// survive `stop` in mpv, so they survive it here too;
    /// `load` must clear both (see the `load` contract).
    paused: bool,
    software_decode: bool,
    /// A load has succeeded before: only then are queued
    /// events stale (from a previous file) and cleared by
    /// `load`. Before the first load there is no previous
    /// file, and fake drivers pre-queue confirmations.
    loaded_once: bool,
}

impl FakeEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_event(&mut self, event: EngineEvent) {
        if self.events.len() >= MAX_FAKE_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    fn record(&mut self, command: FakeCommand) {
        if self.commands.len() >= MAX_FAKE_COMMANDS {
            self.commands.remove(0);
            self.dropped_commands += 1;
        }
        self.commands.push(command);
    }

    fn check_fail_next(&mut self) -> Result<(), EngineError> {
        match self.fail_next_command.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Make the next `load` call fail with `error`.
    pub fn fail_next_load(&mut self, error: EngineError) {
        self.fail_next_load = Some(error);
    }

    /// Make the next non-load command fail with `error`
    /// (transaction rollback tests). Every non-load command
    /// honours it — pause/resume/volume/mute/speed/subtitle
    /// add/stop/shutdown included, not just track/sync/seek —
    /// and a failed command records nothing and changes no
    /// mock state. Note `Player::load` re-asserts controls
    /// after the load itself, so arming this before a load
    /// fails that re-assert, in command order.
    pub fn fail_next_command(&mut self, error: EngineError) {
        self.fail_next_command = Some(error);
    }

    /// Mock: install a track list as if mpv reported it, and
    /// queue [`EngineEvent::TracksChanged`] like the real
    /// engine's `track-list` observation would.
    pub fn set_track_list(&mut self, tracks: Vec<TrackInfo>) {
        let (tracks, _dropped) = sanitize_track_list(tracks);
        self.tracks = tracks;
        self.push_event(EngineEvent::TracksChanged(self.tracks.clone()));
    }

    /// Mock: report `hwdec-current` as if mpv did, queueing
    /// [`EngineEvent::HwdecCurrentChanged`].
    pub fn set_hwdec_current(&mut self, current: Option<&str>) {
        self.hwdec_current = sanitize_hwdec_current(current);
        self.push_event(EngineEvent::HwdecCurrentChanged(self.hwdec_current.clone()));
    }

    /// Mock retained `pause` property (see field docs).
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Mock retained `hwdec=no` from a software-decode retry.
    pub fn software_decode_active(&self) -> bool {
        self.software_decode
    }

    /// Reflect a selection in the mock track flags, touching
    /// only tracks of `kind` — selecting a subtitle must never
    /// disturb the audio flags (SPI-07), mirroring mpv
    /// re-emitting `track-list` after `sid`/`aid` changes.
    fn apply_mock_selection(&mut self, kind: TrackKind, id: Option<i64>) {
        for track in &mut self.tracks {
            if track.kind == kind {
                track.selected = Some(track.id) == id;
            }
        }
        if !self.tracks.is_empty() {
            self.push_event(EngineEvent::TracksChanged(self.tracks.clone()));
        }
    }
}

impl MpvEngine for FakeEngine {
    fn load(&mut self, source: &GatedStream, resume_secs: f64) -> Result<(), EngineError> {
        if let Some(error) = self.fail_next_load.take() {
            return Err(error);
        }
        self.record(FakeCommand::Load {
            host: source.url().host_str().map(str::to_owned),
            header_names: source
                .headers()
                .headers()
                .iter()
                .map(|(name, _)| name.clone())
                .collect(),
            resume_secs,
        });
        // Cross-load hygiene (load contract): stale events from
        // the previous file are discarded, retained pause is
        // cleared, and a one-shot software-decode retry does
        // not leak into this load.
        if self.loaded_once {
            self.events.clear();
        }
        self.loaded_once = true;
        self.paused = false;
        self.software_decode = false;
        // A new file has no track list until the engine reports
        // one; hwdec-current is re-reported for the new load
        // (mirrors the real engine's FileLoaded re-emit).
        self.tracks.clear();
        if self.hwdec_current.is_some() {
            self.push_event(EngineEvent::HwdecCurrentChanged(self.hwdec_current.clone()));
        }
        Ok(())
    }
    fn pause(&mut self) -> Result<(), EngineError> {
        self.check_fail_next()?;
        self.record(FakeCommand::Pause);
        self.paused = true;
        Ok(())
    }
    fn resume(&mut self) -> Result<(), EngineError> {
        self.check_fail_next()?;
        self.record(FakeCommand::Resume);
        self.paused = false;
        Ok(())
    }
    fn seek_to(&mut self, position_secs: f64) -> Result<(), EngineError> {
        // Honour fail-next like the other commands, so watchdog
        // reconnect-seek execution failure is testable.
        self.check_fail_next()?;
        self.record(FakeCommand::SeekTo(position_secs));
        Ok(())
    }
    fn set_volume(&mut self, volume: f64) -> Result<(), EngineError> {
        self.check_fail_next()?;
        self.record(FakeCommand::SetVolume(volume));
        Ok(())
    }
    fn set_muted(&mut self, muted: bool) -> Result<(), EngineError> {
        self.check_fail_next()?;
        self.record(FakeCommand::SetMuted(muted));
        Ok(())
    }
    fn set_speed(&mut self, speed: f64) -> Result<(), EngineError> {
        self.check_fail_next()?;
        self.record(FakeCommand::SetSpeed(speed));
        Ok(())
    }
    fn add_subtitle_file(&mut self, path: &Path) -> Result<(), EngineError> {
        self.add_subtitle_file_with_metadata(path, None, None)
    }
    fn add_subtitle_file_with_metadata(
        &mut self,
        path: &Path,
        lang: Option<&str>,
        title: Option<&str>,
    ) -> Result<(), EngineError> {
        self.check_fail_next()?;
        self.record(FakeCommand::AddSubtitleFile {
            file_name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            lang: lang.map(str::to_owned),
            title: title.map(str::to_owned),
        });
        Ok(())
    }
    fn set_subtitle_codepage(&mut self, encoding: SubtitleEncoding) -> Result<(), EngineError> {
        self.check_fail_next()?;
        self.record(FakeCommand::SetSubtitleCodepage(
            encoding.mpv_codepage().to_owned(),
        ));
        Ok(())
    }
    fn select_audio_track(&mut self, id: Option<i64>) -> Result<(), EngineError> {
        self.check_fail_next()?;
        self.record(FakeCommand::SelectAudioTrack(id));
        self.apply_mock_selection(TrackKind::Audio, id);
        Ok(())
    }
    fn select_subtitle_track(&mut self, id: Option<i64>) -> Result<(), EngineError> {
        self.check_fail_next()?;
        self.record(FakeCommand::SelectSubtitleTrack(id));
        // Subtitle selection touches subtitle flags only (SPI-07).
        self.apply_mock_selection(TrackKind::Subtitle, id);
        Ok(())
    }
    fn set_sub_delay(&mut self, delay_secs: f64) -> Result<(), EngineError> {
        self.check_fail_next()?;
        self.record(FakeCommand::SetSubDelay(delay_secs));
        Ok(())
    }
    fn set_sub_speed(&mut self, speed: f64) -> Result<(), EngineError> {
        self.check_fail_next()?;
        self.record(FakeCommand::SetSubSpeed(speed));
        Ok(())
    }
    fn set_audio_delay(&mut self, delay_secs: f64) -> Result<(), EngineError> {
        self.check_fail_next()?;
        self.record(FakeCommand::SetAudioDelay(delay_secs));
        Ok(())
    }
    fn set_software_decode(&mut self) -> Result<(), EngineError> {
        self.check_fail_next()?;
        self.record(FakeCommand::SetSoftwareDecode);
        self.software_decode = true;
        Ok(())
    }
    fn stop(&mut self) -> Result<(), EngineError> {
        self.check_fail_next()?;
        self.record(FakeCommand::Stop);
        self.tracks.clear();
        self.events.clear();
        // mpv retains `pause`/`hwdec` across stop; so does the
        // mock. Clearing them is `load`'s job.
        Ok(())
    }
    fn shutdown(&mut self) -> Result<(), EngineError> {
        self.check_fail_next()?;
        self.record(FakeCommand::Shutdown);
        self.tracks.clear();
        self.events.clear();
        self.paused = false;
        self.software_decode = false;
        Ok(())
    }
    fn poll_event(&mut self) -> Option<EngineEvent> {
        self.events.pop_front()
    }
    fn discard_pending_events(&mut self) {
        self.events.clear();
    }
    fn track_list(&self) -> &[TrackInfo] {
        &self.tracks
    }
    fn hwdec_current(&self) -> Option<&str> {
        self.hwdec_current.as_deref()
    }
}

/// Load-once engine slot (Workstream A: load libmpv once, reuse
/// across titles). The factory runs at most once successfully;
/// a failed creation is *not* cached as success, but the failure
/// is remembered so repeated play presses do not re-attempt a
/// DLL load in a hot loop — `reset` after reinstall/repair.
/// Playback commands delegate to the single created engine.
pub struct EngineSlot<E: MpvEngine> {
    engine: Option<E>,
    failure: Option<EngineError>,
    pub creations: u32,
}

impl<E: MpvEngine> Default for EngineSlot<E> {
    fn default() -> Self {
        Self {
            engine: None,
            failure: None,
            creations: 0,
        }
    }
}

impl<E: MpvEngine> EngineSlot<E> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_loaded(&self) -> bool {
        self.engine.is_some()
    }

    pub fn failure(&self) -> Option<&EngineError> {
        self.failure.as_ref()
    }

    /// Get the engine, creating it on first use only.
    pub fn get_or_create<F: FnOnce() -> Result<E, EngineError>>(
        &mut self,
        factory: F,
    ) -> Result<&mut E, EngineError> {
        if self.engine.is_none() {
            if let Some(failure) = &self.failure {
                return Err(failure.clone());
            }
            match factory() {
                Ok(engine) => {
                    self.creations += 1;
                    self.engine = Some(engine);
                }
                Err(error) => {
                    self.failure = Some(error.clone());
                    return Err(error);
                }
            }
        }
        Ok(self.engine.as_mut().expect("engine just created"))
    }

    /// Forget a cached failure (e.g. after the user reinstalls /
    /// restores the DLL) so the next attempt retries creation.
    /// A successfully created engine is kept — load once means
    /// load once.
    pub fn reset_failure(&mut self) {
        self.failure = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_slot_loads_once_and_caches_failure() {
        let mut slot: EngineSlot<FakeEngine> = EngineSlot::new();
        for _ in 0..5 {
            slot.get_or_create(|| Ok(FakeEngine::new())).unwrap();
        }
        assert_eq!(slot.creations, 1);
        assert!(slot.is_loaded());

        let mut slot: EngineSlot<FakeEngine> = EngineSlot::new();
        let mut factory_calls = 0;
        for _ in 0..3 {
            let result = slot.get_or_create(|| {
                factory_calls += 1;
                Err(EngineError::Unavailable(
                    UnavailableCause::LibraryMissing.reason("libmpv-2.dll"),
                ))
            });
            assert!(result.is_err());
        }
        // Failure cached: factory ran once, not per play press.
        assert_eq!(factory_calls, 1);
        slot.reset_failure();
        slot.get_or_create(|| Ok(FakeEngine::new())).unwrap();
        assert_eq!(slot.creations, 1);
    }

    #[test]
    fn fake_engine_queues_are_bounded() {
        let mut fake = FakeEngine::new();
        for _ in 0..(MAX_FAKE_COMMANDS + 50) {
            fake.pause().unwrap();
        }
        assert_eq!(fake.commands.len(), MAX_FAKE_COMMANDS);
        assert_eq!(fake.dropped_commands, 50);
        for _ in 0..(MAX_FAKE_EVENTS + 10) {
            fake.push_event(EngineEvent::Resumed);
        }
        let mut drained = 0;
        while fake.poll_event().is_some() {
            drained += 1;
        }
        assert_eq!(drained, MAX_FAKE_EVENTS);
    }

    #[test]
    fn fake_load_clears_stale_events_pause_and_software_decode() {
        // Load contract: pending events from the previous file,
        // retained pause, and one-shot hwdec=no must not leak
        // into the next load — including via stop-then-load,
        // where mpv retains pause/hwdec across the stop.
        let stream: lighthouse_addon::Stream =
            serde_json::from_str(r#"{"url":"https://cdn.example.org/movie.mkv"}"#).unwrap();
        let gated = GatedStream::from_stream(&stream, None).unwrap();
        let mut fake = FakeEngine::new();
        fake.load(&gated, 0.0).unwrap(); // previous title
        fake.pause().unwrap();
        fake.set_software_decode().unwrap();
        fake.push_event(EngineEvent::Ended);
        fake.stop().unwrap();
        assert!(fake.is_paused(), "stop retains pause, like mpv");
        assert!(fake.software_decode_active(), "stop retains hwdec=no");
        fake.push_event(EngineEvent::Ended);
        fake.load(&gated, 0.0).unwrap();
        assert!(!fake.is_paused(), "load must clear retained pause");
        assert!(
            !fake.software_decode_active(),
            "load must restore configured hwdec"
        );
        assert_eq!(fake.poll_event(), None, "stale Ended survived load");

        fake.push_event(EngineEvent::Position {
            position_secs: 10.0,
            duration_secs: 600.0,
        });
        fake.discard_pending_events();
        assert_eq!(fake.poll_event(), None);
    }

    #[test]
    fn fake_fail_next_honoured_by_every_non_load_command() {
        // fail_next_command promises "next non-load command";
        // pause/volume/stop previously ignored it, so failure
        // paths for those commands were untestable with the fake.
        let mut fake = FakeEngine::new();
        let arm = |fake: &mut FakeEngine| {
            fake.fail_next_command(EngineError::CommandFailed("boom".into()));
        };
        arm(&mut fake);
        assert!(fake.pause().is_err());
        assert!(!fake.is_paused(), "failed pause changed mock state");
        arm(&mut fake);
        assert!(fake.resume().is_err());
        arm(&mut fake);
        assert!(fake.set_volume(40.0).is_err());
        arm(&mut fake);
        assert!(fake.set_muted(true).is_err());
        arm(&mut fake);
        assert!(fake.set_speed(1.5).is_err());
        arm(&mut fake);
        assert!(fake.add_subtitle_file(Path::new("subs.srt")).is_err());
        arm(&mut fake);
        assert!(fake.stop().is_err());
        arm(&mut fake);
        assert!(fake.shutdown().is_err());
        assert!(fake.commands.is_empty(), "failed commands recorded");
        // One-shot: the next command after a failure succeeds.
        fake.pause().unwrap();
        assert!(fake.is_paused());
    }

    #[test]
    fn unavailable_engine_retains_settings_but_refuses_playback() {
        let mut engine = UnavailableEngine::with_cause(
            UnavailableCause::LibraryMissing,
            "libmpv-2.dll not beside the exe",
        );
        assert_eq!(engine.cause(), UnavailableCause::LibraryMissing);
        // Settings accepted (retained by Player), playback refused.
        assert!(engine.set_volume(40.0).is_ok());
        assert!(engine.set_muted(true).is_ok());
        assert!(engine.set_speed(1.5).is_ok());
        assert!(engine.pause().is_err());
        assert!(engine.stop().is_ok());
        assert!(engine.shutdown().is_ok());
        // Track selection reports the same honest cause, and
        // readback is empty/unknown rather than fabricated.
        match engine.select_subtitle_track(Some(1)) {
            Err(EngineError::Unavailable(reason)) => {
                assert!(reason.contains("dll-missing"), "{reason}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
        assert!(engine.track_list().is_empty());
        assert_eq!(engine.hwdec_current(), None);
    }

    #[test]
    fn fake_readback_and_subtitle_selection_never_touches_audio() {
        // Mock engine: labelled fake readback, no decoding.
        let mut fake = FakeEngine::new();
        let mut audio = TrackInfo::new(2, TrackKind::Audio, "aac");
        audio.selected = true;
        let sub = TrackInfo::new(3, TrackKind::Subtitle, "subrip");
        fake.set_track_list(vec![audio, sub]);
        fake.set_hwdec_current(Some("D3D11VA"));
        assert_eq!(fake.track_list().len(), 2);
        assert_eq!(fake.hwdec_current(), Some("d3d11va"));
        assert!(matches!(
            fake.poll_event(),
            Some(EngineEvent::TracksChanged(_))
        ));
        assert_eq!(
            fake.poll_event(),
            Some(EngineEvent::HwdecCurrentChanged(Some("d3d11va".to_owned())))
        );

        fake.select_subtitle_track(Some(3)).unwrap();
        let tracks = fake.track_list();
        assert!(tracks[0].selected, "audio selection must survive sid");
        assert!(tracks[1].selected);
        fake.select_subtitle_track(None).unwrap();
        let tracks = fake.track_list();
        assert!(tracks[0].selected, "subtitle-off must not touch audio");
        assert!(!tracks[1].selected);
    }

    #[test]
    fn fake_records_subtitle_lang_and_title_and_box_forwards_them() {
        // Fetched subtitles land in cache files (`<sha256>.srt`)
        // whose names carry no language/title, so the metadata
        // variant is the only way the reported track gets
        // labelled. FakeEngine must record exactly what it was
        // handed, and the Box wrapper (factory/thread hand
        // engines around boxed) must forward, not drop to the
        // trait default.
        let mut fake = FakeEngine::new();
        fake.add_subtitle_file_with_metadata(
            Path::new("/cache/deadbeef.srt"),
            Some("fa"),
            Some("Persian (SDH)"),
        )
        .unwrap();
        fake.add_subtitle_file(Path::new("/subs/Movie.eng.srt"))
            .unwrap();
        assert_eq!(
            fake.commands,
            vec![
                FakeCommand::AddSubtitleFile {
                    file_name: "deadbeef.srt".to_owned(),
                    lang: Some("fa".to_owned()),
                    title: Some("Persian (SDH)".to_owned()),
                },
                FakeCommand::AddSubtitleFile {
                    file_name: "Movie.eng.srt".to_owned(),
                    lang: None,
                    title: None,
                },
            ]
        );

        let mut boxed: Box<FakeEngine> = Box::new(FakeEngine::new());
        boxed
            .add_subtitle_file_with_metadata(Path::new("/cache/x.srt"), Some("en"), None)
            .unwrap();
        assert_eq!(
            boxed.commands,
            vec![FakeCommand::AddSubtitleFile {
                file_name: "x.srt".to_owned(),
                lang: Some("en".to_owned()),
                title: None,
            }]
        );

        // Unavailable keeps its classified cause on this path too.
        let mut unavailable = UnavailableEngine::with_cause(
            UnavailableCause::LibraryMissing,
            "libmpv-2.dll not beside the exe",
        );
        match unavailable.add_subtitle_file_with_metadata(
            Path::new("/cache/x.srt"),
            Some("en"),
            Some("English"),
        ) {
            Err(EngineError::Unavailable(reason)) => {
                assert!(reason.contains("dll-missing"), "{reason}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn metadata_variant_defaults_to_plain_add_for_older_engines() {
        // Engines that predate the metadata variant keep
        // compiling and still add the subtitle (unlabelled)
        // instead of failing: metadata is a labelling nicety,
        // never a reason the subtitle does not load.
        #[derive(Default)]
        struct PlainOnlyEngine {
            added: Vec<String>,
        }
        impl MpvEngine for PlainOnlyEngine {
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
            fn set_volume(&mut self, _v: f64) -> Result<(), EngineError> {
                Ok(())
            }
            fn set_muted(&mut self, _m: bool) -> Result<(), EngineError> {
                Ok(())
            }
            fn set_speed(&mut self, _s: f64) -> Result<(), EngineError> {
                Ok(())
            }
            fn add_subtitle_file(&mut self, path: &Path) -> Result<(), EngineError> {
                self.added.push(path.display().to_string());
                Ok(())
            }
            fn stop(&mut self) -> Result<(), EngineError> {
                Ok(())
            }
            fn shutdown(&mut self) -> Result<(), EngineError> {
                Ok(())
            }
            fn poll_event(&mut self) -> Option<EngineEvent> {
                None
            }
        }

        let mut engine = PlainOnlyEngine::default();
        engine
            .add_subtitle_file_with_metadata(Path::new("/cache/x.srt"), Some("en"), Some("English"))
            .unwrap();
        assert_eq!(engine.added, vec!["/cache/x.srt".to_owned()]);
    }
}
