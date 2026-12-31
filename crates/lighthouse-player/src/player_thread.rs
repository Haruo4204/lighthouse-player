//! Player thread ownership (T2-6): the engine lives on a
//! dedicated thread; the UI thread only sends commands and
//! drains events/snapshots.
//!
//! Why: libmpv calls (and especially `mpv_terminate_destroy`)
//! can block on network/decoder teardown, and the Windows
//! embedding has thread-affinity constraints. The engine —
//! real, fake, or unavailable — is therefore created, used, and
//! destroyed on one named thread (`chez-haruo-player`), never
//! touched from the UI thread.
//!
//! Shape:
//! - [`ThreadedEngine`] is the UI-side handle and itself
//!   implements [`MpvEngine`], so it drops into the existing
//!   `Player<E, S>` state machine unchanged:
//!   `Player::new(ThreadedEngine::spawn_default(wid).0, sink)`.
//! - Commands go over a **bounded** channel; each carries a
//!   one-shot reply. A full queue fails the command immediately
//!   instead of blocking the UI or growing without limit.
//!   Latency-tolerant commands (pause/resume/seek/volume/mute/
//!   speed, plus `stop` and discard) are
//!   **fire-and-forget** (P1-3): queueing is all the caller
//!   does, `Ok` means queued not applied, state stays
//!   engine-confirmed via events, and a later failure surfaces
//!   via [`ThreadedEngine::take_command_error`]. Only commands
//!   whose caller acts on the result (load, track selection,
//!   subtitle add/codepage, subtitle/audio delay+drift — the
//!   state machine records the correction as applied on `Ok`,
//!   so a queued failure would leave snapshot and engine
//!   diverged — and software-decode fallback) wait for the
//!   reply, at most [`PlayerThreadConfig::command_timeout`].
//!   Spawn likewise waits at most
//!   [`PlayerThreadConfig::spawn_timeout`] for the factory,
//!   and `spawn_default` never runs two default engines at
//!   once (same-window safety): drop the old session before
//!   spawning its replacement. A timeout is
//!   **not terminal** (P0-2): the outstanding reply is tracked
//!   and reconciled on later calls, so the handle unwedges by
//!   itself once the engine recovers. A command that times out
//!   while still queued is cancelled before execution (its
//!   `Err` is honest); one already executing inside the engine
//!   cannot be cancelled, so `Stop`/`DiscardPending`/`Shutdown`
//!   are never cancelled and always queue behind it — a
//!   best-effort `stop` after a timed-out `load` therefore
//!   executes right after the late load and reconciles it
//!   instead of the title playing behind the caller's Error.
//! - Events are **generation-tagged** at the thread boundary
//!   (P0-1): `discard_pending_events`, a reload, and `stop`
//!   bump the generation on-thread, clear the held pending
//!   queue, and seal event delivery until the next load, so
//!   stale events from the previous title — in the UI channel,
//!   held in pending, still in the engine, or generated after
//!   the discard — cannot be applied to the next title. After
//!   a reload, events preceding the new `FileLoaded` (an old
//!   file's `Ended`/`Position`/`Paused` generated during
//!   loadfile replace) are dropped as stale; `Error` may
//!   legitimately precede `FileLoaded` and is delivered.
//! - Engine events are pumped by the player thread into a
//!   **bounded** event channel, drained via
//!   `MpvEngine::poll_event` (what `Player::poll` already does)
//!   or [`ThreadedEngine::drain_events`]. Under flood, droppable
//!   `Position` events are dropped/coalesced first; critical
//!   events (ended/error/shutdown/tracks/hwdec) are held in a
//!   bounded pending queue on the player thread. Every drop is
//!   counted in [`EngineSnapshot::dropped_events`] — loss is
//!   visible, never silent. At thread exit, held critical
//!   events that could not flush into a full channel are
//!   handed to the handle (P1-4) and drain after the channel,
//!   in order, so shutdown never abandons `Ended`/`Error`.
//! - Readback snapshots ([`EngineSnapshot`]: track list,
//!   selection, `hwdec-current`, counters) are published on a
//!   bounded snapshot channel whenever they change;
//!   [`ThreadedEngine::snapshot`] returns the latest.
//!
//! Shutdown: [`ThreadedEngine::shutdown_timeout`] sends the
//! shutdown command and waits up to the caller's timeout for
//! the thread to finish, then joins it. On timeout the thread
//! is **detached, not killed** (Rust cannot safely kill a
//! thread, and killing one inside libmpv would corrupt the
//! process): it still owns the engine, the DLL stays loaded,
//! and it exits on its own if/when the engine unblocks, or at
//! process exit. The handle reports the timeout honestly and
//! refuses further commands. `Drop` performs the same bounded
//! shutdown with the configured timeout, so dropping the handle
//! can never hang the UI indefinitely.
//!
//! Panic safety (P1-5): every engine touchpoint — factory,
//! command execution, event pumping (`poll_event`), snapshot
//! publishing (`track_list`/`hwdec_current`), shutdown, and
//! engine destroy — runs under `catch_unwind`, and an exit
//! guard owns the final reporting on every path. A panicking
//! engine is never touched again; the thread exits, an
//! `Error` event is delivered after any handed-over pending
//! events, `is_alive` goes false only after the engine is
//! destroyed, and shutdown reports `Joined` for the exited
//! thread instead of claiming a detached live one.

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::encoding::SubtitleEncoding;
use crate::engine::{EngineError, EngineEvent, MpvEngine};
use crate::errors::UnavailableCause;
use crate::factory::{load_default_or_unavailable, EngineFactoryOutcome};
use crate::gate::GatedStream;
use crate::tracks::{TrackInfo, TrackSelection};

/// Default bounded command queue depth. UI commands are
/// human-rate; 64 absorbs slider/key-repeat bursts.
pub const DEFAULT_COMMAND_CAPACITY: usize = 64;
/// Default bounded event queue depth (position reports are the
/// bulk; they are droppable under flood).
pub const DEFAULT_EVENT_CAPACITY: usize = 256;
/// Default bounded snapshot queue depth; only the latest
/// matters, so this stays small.
pub const DEFAULT_SNAPSHOT_CAPACITY: usize = 16;
/// Critical events held on the player thread while the event
/// channel is full, before oldest-first dropping (counted).
const MAX_PENDING_EVENTS: usize = 512;
/// Engine events drained per player-thread loop iteration.
const MAX_EVENTS_PER_PUMP: usize = 256;

/// Tunables for [`ThreadedEngine`]. All queues are bounded;
/// capacities of 0 are clamped to 1.
#[derive(Debug, Clone, Copy)]
pub struct PlayerThreadConfig {
    pub command_capacity: usize,
    pub event_capacity: usize,
    pub snapshot_capacity: usize,
    /// How often the player thread polls the engine for events
    /// when idle. Commands wake it immediately.
    pub poll_interval: Duration,
    /// Max time a command caller waits for the engine's reply
    /// before the handle is marked wedged.
    pub command_timeout: Duration,
    /// Default shutdown wait (also used by `Drop` and by
    /// `MpvEngine::shutdown`). E7 target: clean exit < 2 s.
    pub shutdown_timeout: Duration,
    /// Max time spawn waits for the factory (DLL load +
    /// `mpv_create`) to report. On timeout spawn returns an
    /// `InitFailed` handle that refuses commands and has a
    /// shutdown already queued behind the factory, so the late
    /// engine is destroyed on-thread and never handed out as
    /// usable (P1-3). The caller must still wait for
    /// `shutdown_timeout` to report `Joined` (or `is_alive`
    /// to go false) before spawning a replacement on the same
    /// window: a detached thread still owns its engine.
    pub spawn_timeout: Duration,
}

impl Default for PlayerThreadConfig {
    fn default() -> Self {
        Self {
            command_capacity: DEFAULT_COMMAND_CAPACITY,
            event_capacity: DEFAULT_EVENT_CAPACITY,
            snapshot_capacity: DEFAULT_SNAPSHOT_CAPACITY,
            poll_interval: Duration::from_millis(5),
            command_timeout: Duration::from_secs(5),
            shutdown_timeout: Duration::from_secs(2),
            spawn_timeout: Duration::from_secs(2),
        }
    }
}

/// Readback snapshot published by the player thread whenever
/// the track list / hwdec / counters change (and once at
/// startup). This is engine-reported truth, not UI state: the
/// `Player` snapshot remains the UI's source for playback state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EngineSnapshot {
    pub tracks: Vec<TrackInfo>,
    pub selection: TrackSelection,
    /// Sanitized `hwdec-current` (`Some("no")` = software).
    pub hwdec_current: Option<String>,
    /// Events dropped by the bounded queues (flood only).
    pub dropped_events: u64,
    /// Commands executed on the player thread so far.
    pub commands_processed: u64,
    /// False in the final snapshot once the player thread has
    /// exited. If the snapshot queue was full that final
    /// snapshot may be dropped; `ThreadedEngine::is_alive` is
    /// the authoritative liveness check.
    pub alive: bool,
}

/// Result of a bounded shutdown attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownOutcome {
    /// Thread finished and was joined. Engine destroyed on the
    /// player thread; DLL unloaded with it.
    Joined,
    /// Thread did not finish within the timeout and was
    /// detached. It still owns the engine and will exit if the
    /// engine unblocks, or at process exit. The handle is dead
    /// either way; do not reuse it.
    TimedOutDetached,
    /// Already shut down (or never started); nothing to join.
    AlreadyShutdown,
}

enum CommandKind {
    Load {
        source: GatedStream,
        resume_secs: f64,
    },
    Pause,
    Resume,
    SeekTo(f64),
    SetVolume(f64),
    SetMuted(bool),
    SetSpeed(f64),
    AddSubtitleFile {
        path: PathBuf,
        /// Owned copies: the command crosses to the player
        /// thread, and the lang/title must reach the engine's
        /// metadata entry point intact (`None`/`None` for the
        /// plain add) or fetched cache-hash subtitles report
        /// back unlabelled.
        lang: Option<String>,
        title: Option<String>,
    },
    SelectAudioTrack(Option<i64>),
    SelectSubtitleTrack(Option<i64>),
    SetSubDelay(f64),
    SetSubScale(f64),
    SetSubSpeed(f64),
    SetAudioDelay(f64),
    SetSubtitleCodepage(SubtitleEncoding),
    SetSoftwareDecode,
    Stop,
    DiscardPending,
    Shutdown,
}

impl CommandKind {
    /// Commands that must execute even if the caller timed out
    /// waiting: cancelling a queued `Stop` would leave a late
    /// load playing behind the caller's Error (P0-2), and a
    /// cancelled discard/shutdown would silently not happen.
    /// Everything else, if it times out while still queued, is
    /// cancelled before execution so its `Err` is honest.
    /// Latency-tolerant commands are fire-and-forget (P1-3):
    /// the caller only queues them, so a blocked engine cannot
    /// freeze the UI for `command_timeout`. `Ok` means queued,
    /// not applied — playback state stays engine-confirmed via
    /// events, and a later failure is surfaced by
    /// [`ThreadedEngine::take_command_error`]. `Stop` and
    /// `DiscardPending` are included so close/reload never
    /// waits behind a wedged command; FIFO ordering still
    /// guarantees they execute after everything queued before
    /// them (a stop queued behind a late load reconciles it,
    /// P0-2). Commands whose caller acts on the result
    /// (`Load`, track selection rollback, subtitle add/codepage,
    /// subtitle/audio delay+drift, software-decode fallback)
    /// stay synchronous, bounded by
    /// `command_timeout`.
    fn is_async(&self) -> bool {
        matches!(
            self,
            CommandKind::Pause
                | CommandKind::Resume
                | CommandKind::SeekTo(_)
                | CommandKind::SetVolume(_)
                | CommandKind::SetMuted(_)
                | CommandKind::SetSpeed(_)
                | CommandKind::Stop
                | CommandKind::DiscardPending
        )
    }

    fn cancellable(&self) -> bool {
        !matches!(
            self,
            CommandKind::Stop | CommandKind::DiscardPending | CommandKind::Shutdown
        )
    }
}

struct CommandReply {
    result: Result<(), EngineError>,
    /// Event generation after the command executed; the handle
    /// adopts it so pre-command events still in the UI channel
    /// are dropped as stale by `poll_event`.
    generation: u64,
}

struct Command {
    kind: CommandKind,
    reply: mpsc::SyncSender<CommandReply>,
    /// Set by the caller on timeout (cancellable kinds only);
    /// the thread checks it before executing.
    cancelled: Arc<AtomicBool>,
}

fn execute(engine: &mut dyn MpvEngine, kind: CommandKind) -> Result<(), EngineError> {
    match kind {
        CommandKind::Load {
            source,
            resume_secs,
        } => engine.load(&source, resume_secs),
        CommandKind::Pause => engine.pause(),
        CommandKind::Resume => engine.resume(),
        CommandKind::SeekTo(position) => engine.seek_to(position),
        CommandKind::SetVolume(volume) => engine.set_volume(volume),
        CommandKind::SetMuted(muted) => engine.set_muted(muted),
        CommandKind::SetSpeed(speed) => engine.set_speed(speed),
        CommandKind::AddSubtitleFile { path, lang, title } => {
            engine.add_subtitle_file_with_metadata(&path, lang.as_deref(), title.as_deref())
        }
        CommandKind::SelectAudioTrack(id) => engine.select_audio_track(id),
        CommandKind::SelectSubtitleTrack(id) => engine.select_subtitle_track(id),
        CommandKind::SetSubDelay(delay) => engine.set_sub_delay(delay),
        CommandKind::SetSubScale(scale) => engine.set_sub_scale(scale),
        CommandKind::SetSubSpeed(speed) => engine.set_sub_speed(speed),
        CommandKind::SetAudioDelay(delay) => engine.set_audio_delay(delay),
        CommandKind::SetSubtitleCodepage(encoding) => engine.set_subtitle_codepage(encoding),
        CommandKind::SetSoftwareDecode => engine.set_software_decode(),
        CommandKind::Stop => engine.stop(),
        CommandKind::DiscardPending => {
            engine.discard_pending_events();
            Ok(())
        }
        CommandKind::Shutdown => engine.shutdown(),
    }
}

fn is_droppable(event: &EngineEvent) -> bool {
    // Position reports supersede each other; buffering percent
    // updates likewise. Everything else is state-changing and
    // must not be lost to a position flood.
    matches!(
        event,
        EngineEvent::Position { .. } | EngineEvent::Buffering { .. }
    )
}

struct Shared {
    alive: AtomicBool,
    dropped_events: AtomicU64,
    /// Mirror of the thread's event generation, so the exit
    /// guard can tag a panic `Error` correctly.
    generation: AtomicU64,
    /// Critical events held while the event channel is full.
    /// Shared (not thread-local) so the exit guard can hand
    /// them to the handle on every exit path — clean, panic,
    /// or disconnect — instead of abandoning them (P1-4).
    pending: Mutex<VecDeque<(u64, EngineEvent)>>,
    /// Events handed over at thread exit, drained by the
    /// handle after the event channel empties, in order.
    final_events: Mutex<VecDeque<(u64, EngineEvent)>>,
    /// Terminal error to append after handed-over pending
    /// events (engine panic); set on-thread, flushed by the
    /// exit guard.
    pending_error: Mutex<Option<String>>,
    /// This thread holds the process-wide default-engine slot
    /// (see `spawn_default`); released only when the thread
    /// actually exits, after the engine is destroyed.
    holds_default_slot: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding one of these locks must not wedge
    // the exit guard: the contents are plain queues/options.
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Process-wide single-default-engine slot (P1-3): two live
/// libmpv engines against the same child window must never
/// exist, so `spawn_default` refuses while a previous default
/// thread is still alive — including detached after a shutdown
/// timeout. Released by the exit guard after engine destroy.
static DEFAULT_ENGINE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// UI-side handle to the player thread. Implements
/// [`MpvEngine`]; see module docs.
pub struct ThreadedEngine {
    commands: Option<mpsc::SyncSender<Command>>,
    events: mpsc::Receiver<(u64, EngineEvent)>,
    /// Current event generation; events tagged with any other
    /// generation are stale (previous title) and dropped.
    generation: u64,
    /// Replies of commands whose caller timed out. Bounded by
    /// the command queue capacity (each entry is a queued or
    /// executing command); reconciled on every handle call.
    outstanding: VecDeque<(mpsc::Receiver<CommandReply>, bool)>,
    /// Latest failure of a fire-and-forget command, surfaced
    /// via `take_command_error` instead of vanishing.
    last_command_error: Option<EngineError>,
    /// Factory did not report within `spawn_timeout`; a
    /// shutdown is queued behind it and commands are refused.
    startup_abandoned: bool,
    snapshots: mpsc::Receiver<EngineSnapshot>,
    done: Option<mpsc::Receiver<()>>,
    join: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
    config: PlayerThreadConfig,
    last_snapshot: Option<EngineSnapshot>,
    shut_down: bool,
}

impl ThreadedEngine {
    /// Spawn the player thread owning `engine`. Works with any
    /// engine: `UnavailableEngine`, `FakeEngine` (mock), or the
    /// real `LibMpvEngine`.
    pub fn spawn<E: MpvEngine + Send + 'static>(engine: E) -> Self {
        Self::spawn_with_config(engine, PlayerThreadConfig::default())
    }

    pub fn spawn_with_config<E: MpvEngine + Send + 'static>(
        engine: E,
        config: PlayerThreadConfig,
    ) -> Self {
        Self::spawn_boxed_with_config(Box::new(engine), config)
    }

    /// Spawn owning a boxed engine (e.g. from
    /// `load_default_or_unavailable`). Prefer `spawn_default` /
    /// `spawn_factory` for libmpv so creation also happens on
    /// the player thread.
    pub fn spawn_boxed(engine: Box<dyn MpvEngine + Send>) -> Self {
        Self::spawn_boxed_with_config(engine, PlayerThreadConfig::default())
    }

    pub fn spawn_boxed_with_config(
        engine: Box<dyn MpvEngine + Send>,
        config: PlayerThreadConfig,
    ) -> Self {
        // Engine already exists; the thread only adopts it, so
        // there is no factory latency to bound — never abandon
        // a boxed engine over scheduling delay.
        Self::spawn_factory_inner(
            move || EngineFactoryOutcome {
                engine,
                unavailable_cause: None,
                detail: None,
            },
            config,
            false,
            None,
        )
        .0
    }

    /// Spawn with the engine created **on the player thread**
    /// by `factory`, returning the factory's unavailable cause
    /// (`None` = real engine). Creation on the player thread
    /// matters for libmpv/Windows thread affinity: the handle
    /// is created, used, and destroyed on one thread.
    ///
    /// Waits at most `config.spawn_timeout` for the factory to
    /// report (P1-3): a hung DLL load / `mpv_create` cannot
    /// hang the UI. On timeout the returned cause is
    /// `InitFailed`, the handle refuses commands, and a
    /// shutdown is already queued so the late engine is
    /// destroyed on-thread; wait for `shutdown_timeout` to
    /// report `Joined` before spawning a replacement.
    pub fn spawn_factory<F>(factory: F) -> (Self, Option<UnavailableCause>)
    where
        F: FnOnce() -> EngineFactoryOutcome + Send + 'static,
    {
        Self::spawn_factory_with_config(factory, PlayerThreadConfig::default())
    }

    pub fn spawn_factory_with_config<F>(
        factory: F,
        config: PlayerThreadConfig,
    ) -> (Self, Option<UnavailableCause>)
    where
        F: FnOnce() -> EngineFactoryOutcome + Send + 'static,
    {
        Self::spawn_factory_inner(factory, config, false, Some(config.spawn_timeout))
    }

    fn spawn_factory_inner<F>(
        factory: F,
        config: PlayerThreadConfig,
        holds_default_slot: bool,
        spawn_wait: Option<Duration>,
    ) -> (Self, Option<UnavailableCause>)
    where
        F: FnOnce() -> EngineFactoryOutcome + Send + 'static,
    {
        let (command_tx, command_rx) = mpsc::sync_channel(config.command_capacity.max(1));
        let (event_tx, event_rx) = mpsc::sync_channel(config.event_capacity.max(1));
        let (snapshot_tx, snapshot_rx) = mpsc::sync_channel(config.snapshot_capacity.max(1));
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let (startup_tx, startup_rx) = mpsc::sync_channel(1);
        let shared = Arc::new(Shared {
            alive: AtomicBool::new(true),
            dropped_events: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            pending: Mutex::new(VecDeque::new()),
            final_events: Mutex::new(VecDeque::new()),
            pending_error: Mutex::new(None),
            holds_default_slot,
        });
        let thread_shared = Arc::clone(&shared);
        let join = std::thread::Builder::new()
            .name("chez-haruo-player".to_owned())
            .spawn(move || {
                run_player_thread(
                    factory,
                    startup_tx,
                    command_rx,
                    event_tx,
                    snapshot_tx,
                    done_tx,
                    thread_shared,
                    config.poll_interval,
                );
            })
            .expect("spawning the player thread");
        // Factory report: cause only; the engine stays on-thread.
        // Bounded wait (P1-3): on timeout, queue a shutdown
        // behind the factory and refuse commands on this handle,
        // so the late engine is destroyed on-thread and never
        // used. `shutdown_timeout` still reports honestly
        // whether that thread has actually exited.
        let startup = match spawn_wait {
            Some(wait) => startup_rx.recv_timeout(wait),
            None => startup_rx
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        let (cause, startup_abandoned) = match startup {
            Ok(cause) => (cause, false),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let (reply_tx, _reply_rx) = mpsc::sync_channel(1);
                let _ = command_tx.try_send(Command {
                    kind: CommandKind::Shutdown,
                    reply: reply_tx,
                    cancelled: Arc::new(AtomicBool::new(false)),
                });
                (Some(UnavailableCause::InitFailed), true)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => (Some(UnavailableCause::Other), true),
        };
        (
            Self {
                commands: Some(command_tx),
                events: event_rx,
                generation: 0,
                outstanding: VecDeque::new(),
                last_command_error: None,
                startup_abandoned,
                snapshots: snapshot_rx,
                done: Some(done_rx),
                join: Some(join),
                shared,
                config,
                last_snapshot: None,
                shut_down: false,
            },
            cause,
        )
    }

    /// The app's one-call wiring: create the default engine
    /// (real libmpv beside the exe, or honest unavailable
    /// fallback) on the player thread. `wid` is the Windows
    /// child-window handle, `None` elsewhere. Returns the
    /// handle plus the unavailable cause when playback is not
    /// available in this build/install.
    ///
    /// Never two default engines (P1-3): while a previous
    /// default player thread is alive — including detached
    /// after a shutdown timeout — this returns an unavailable
    /// handle with cause `InitFailed` instead of creating a
    /// second engine against the same window. Drop/shut down
    /// the old session first (session replacement order), then
    /// spawn the new one.
    pub fn spawn_default(wid: Option<i64>) -> (Self, Option<UnavailableCause>) {
        // Reject an invalid wid before claiming the
        // single-default-engine slot: Some(0) would make mpv
        // open its own window while the app believes video is
        // embedded, and a doomed spawn must not churn the slot
        // a healthy replacement is waiting on.
        if let Err(reason) = crate::geometry::validate_wid(wid) {
            let reason = UnavailableCause::InitFailed.reason(reason);
            let engine = Self::spawn_boxed(Box::new(crate::UnavailableEngine::new(reason)));
            return (engine, Some(UnavailableCause::InitFailed));
        }
        if DEFAULT_ENGINE_ACTIVE
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            let reason = UnavailableCause::InitFailed
                .reason("previous player engine is still shutting down");
            let engine = Self::spawn_boxed(Box::new(crate::UnavailableEngine::new(reason)));
            return (engine, Some(UnavailableCause::InitFailed));
        }
        let config = PlayerThreadConfig::default();
        Self::spawn_factory_inner(
            move || load_default_or_unavailable(wid),
            config,
            true,
            Some(config.spawn_timeout),
        )
    }

    /// Latest readback snapshot, draining any queued older ones.
    /// `None` until the thread publishes its startup snapshot
    /// (immediately after spawn, in practice).
    pub fn snapshot(&mut self) -> Option<EngineSnapshot> {
        self.reconcile_outstanding();
        while let Ok(snapshot) = self.snapshots.try_recv() {
            self.last_snapshot = Some(snapshot);
        }
        self.last_snapshot.clone()
    }

    /// Drain up to `max` pending engine events without blocking.
    /// Alternative to `poll_event` for callers not using
    /// `Player`; do not mix the two (they share one queue).
    pub fn drain_events(&mut self, max: usize) -> Vec<EngineEvent> {
        self.reconcile_outstanding();
        let mut drained = Vec::new();
        while drained.len() < max {
            match self.next_event() {
                Some(event) => drained.push(event),
                None => break,
            }
        }
        drained
    }

    /// Next current-generation event: event channel first, then
    /// events handed over at thread exit (P1-4), preserving
    /// order. Stale previous-title events are dropped.
    fn next_event(&mut self) -> Option<EngineEvent> {
        loop {
            match self.events.try_recv() {
                Ok((generation, event)) if generation == self.generation => {
                    return Some(event);
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        loop {
            let next = lock(&self.shared.final_events).pop_front();
            match next {
                Some((generation, event)) if generation == self.generation => {
                    return Some(event);
                }
                Some(_) => continue,
                None => return None,
            }
        }
    }

    /// Latest failure of a fire-and-forget command (P1-3), if
    /// any since the last call. Async `Ok` means queued, not
    /// applied; this is how a later rejection surfaces instead
    /// of vanishing. Playback state itself stays
    /// engine-confirmed via events.
    pub fn take_command_error(&mut self) -> Option<EngineError> {
        self.reconcile_outstanding();
        self.last_command_error.take()
    }

    /// Drop outstanding timed-out replies that have since
    /// arrived (adopting any newer event generation), keeping
    /// only commands still queued/executing. This is the
    /// un-wedge path: once the engine recovers, the next handle
    /// call reconciles and commands flow normally again.
    fn reconcile_outstanding(&mut self) {
        let mut generation = self.generation;
        let mut last_error = None;
        self.outstanding
            .retain(|(reply_rx, report_error)| match reply_rx.try_recv() {
                Ok(reply) => {
                    generation = generation.max(reply.generation);
                    if *report_error {
                        if let Err(error) = reply.result {
                            last_error = Some(error);
                        }
                    }
                    false
                }
                Err(mpsc::TryRecvError::Empty) => true,
                Err(mpsc::TryRecvError::Disconnected) => false,
            });
        self.generation = generation;
        if last_error.is_some() {
            self.last_command_error = last_error;
        }
    }

    pub fn is_alive(&self) -> bool {
        self.shared.alive.load(Ordering::SeqCst)
    }

    /// Events dropped by the bounded queues so far (flood only).
    pub fn dropped_events(&self) -> u64 {
        self.shared.dropped_events.load(Ordering::SeqCst)
    }

    /// Queue a command without waiting. Returns its reply
    /// receiver and cancellation flag.
    fn enqueue_command(
        &mut self,
        kind: CommandKind,
    ) -> Result<(mpsc::Receiver<CommandReply>, Arc<AtomicBool>), EngineError> {
        self.reconcile_outstanding();
        if self.shut_down {
            return Err(EngineError::CommandFailed(
                "player thread has shut down".to_owned(),
            ));
        }
        if self.startup_abandoned {
            return Err(EngineError::Unavailable(
                UnavailableCause::InitFailed.reason("engine factory did not report in time"),
            ));
        }
        let Some(commands) = &self.commands else {
            return Err(EngineError::CommandFailed(
                "player thread has shut down".to_owned(),
            ));
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        match commands.try_send(Command {
            kind,
            reply: reply_tx,
            cancelled: Arc::clone(&cancelled),
        }) {
            Ok(()) => Ok((reply_rx, cancelled)),
            Err(mpsc::TrySendError::Full(_)) => Err(EngineError::CommandFailed(
                "player command queue is full".to_owned(),
            )),
            Err(mpsc::TrySendError::Disconnected(_)) => Err(EngineError::CommandFailed(
                "player thread has exited".to_owned(),
            )),
        }
    }

    /// Fire-and-forget command (P1-3): queue and return
    /// immediately; the reply is reconciled on later handle
    /// calls and a failure surfaces via `take_command_error`.
    fn send_command_async(&mut self, kind: CommandKind) -> Result<(), EngineError> {
        debug_assert!(kind.is_async());
        // Stop/discard bump the thread generation when they
        // execute; bump ours now so events the old title
        // already queued (or queues before execution) are
        // dropped as stale instead of applied after the stop.
        let bumps_generation = matches!(kind, CommandKind::Stop | CommandKind::DiscardPending);
        let (reply_rx, _cancelled) = self.enqueue_command(kind)?;
        if bumps_generation {
            self.generation += 1;
        }
        self.outstanding.push_back((reply_rx, true));
        Ok(())
    }

    fn send_command(&mut self, kind: CommandKind) -> Result<(), EngineError> {
        let cancellable = kind.cancellable();
        let (reply_rx, cancelled) = self.enqueue_command(kind)?;
        match reply_rx.recv_timeout(self.config.command_timeout) {
            Ok(reply) => {
                self.generation = self.generation.max(reply.generation);
                reply.result
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Not terminal (P0-2): track the outstanding
                // reply for reconciliation instead of wedging
                // forever. A still-queued cancellable command
                // is cancelled before execution; one already
                // executing cannot be, which is why Stop (never
                // cancelled) queues behind it and reconciles a
                // late load. Later commands likewise queue in
                // FIFO order rather than failing fast.
                if cancellable {
                    cancelled.store(true, Ordering::SeqCst);
                }
                self.outstanding.push_back((reply_rx, false));
                Err(EngineError::CommandFailed(
                    "player engine did not respond in time".to_owned(),
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(EngineError::CommandFailed(
                "player thread exited without replying".to_owned(),
            )),
        }
    }

    /// Bounded clean shutdown: send shutdown, wait up to
    /// `timeout` for the player thread to finish destroying the
    /// engine, then join it. On timeout the thread is detached
    /// (see module docs) and [`ShutdownOutcome::TimedOutDetached`]
    /// is returned — this call itself never blocks past
    /// `timeout` (plus scheduling slack).
    pub fn shutdown_timeout(&mut self, timeout: Duration) -> ShutdownOutcome {
        if self.shut_down {
            return ShutdownOutcome::AlreadyShutdown;
        }
        self.shut_down = true;
        // Best-effort shutdown command. If the queue is full or
        // the engine is blocked inside another call, this may sit
        // behind it; the done-wait below is the real bound.
        // Closing the command channel afterwards also tells the
        // thread to shut the engine down when it next loops.
        if let Some(commands) = &self.commands {
            let (reply_tx, _reply_rx) = mpsc::sync_channel(1);
            let _ = commands.try_send(Command {
                kind: CommandKind::Shutdown,
                reply: reply_tx,
                cancelled: Arc::new(AtomicBool::new(false)),
            });
        }
        self.commands = None;
        // `Disconnected` means the thread already exited (its
        // exit guard sends `done` on every path, P1-5): that is
        // Joined, never a detached live thread.
        let finished = match &self.done {
            Some(done) => match done.recv_timeout(timeout) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => true,
                Err(mpsc::RecvTimeoutError::Timeout) => false,
            },
            None => true,
        };
        self.done = None;
        if finished {
            if let Some(join) = self.join.take() {
                // Done was signalled; join cannot block for long.
                let _ = join.join();
            }
            ShutdownOutcome::Joined
        } else {
            // Detach: dropping the JoinHandle leaves the thread
            // running with sole ownership of the engine.
            self.join = None;
            ShutdownOutcome::TimedOutDetached
        }
    }
}

impl Drop for ThreadedEngine {
    fn drop(&mut self) {
        // Bounded: a wedged engine must not hang UI teardown.
        let timeout = self.config.shutdown_timeout;
        let _ = self.shutdown_timeout(timeout);
    }
}

impl MpvEngine for ThreadedEngine {
    fn load(&mut self, source: &GatedStream, resume_secs: f64) -> Result<(), EngineError> {
        self.send_command(CommandKind::Load {
            source: source.clone(),
            resume_secs,
        })
    }
    fn pause(&mut self) -> Result<(), EngineError> {
        self.send_command_async(CommandKind::Pause)
    }
    fn resume(&mut self) -> Result<(), EngineError> {
        self.send_command_async(CommandKind::Resume)
    }
    fn seek_to(&mut self, position_secs: f64) -> Result<(), EngineError> {
        self.send_command_async(CommandKind::SeekTo(position_secs))
    }
    fn set_volume(&mut self, volume: f64) -> Result<(), EngineError> {
        self.send_command_async(CommandKind::SetVolume(volume))
    }
    fn set_muted(&mut self, muted: bool) -> Result<(), EngineError> {
        self.send_command_async(CommandKind::SetMuted(muted))
    }
    fn set_speed(&mut self, speed: f64) -> Result<(), EngineError> {
        self.send_command_async(CommandKind::SetSpeed(speed))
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
        // Synchronous like the plain add (caller acts on the
        // result); lang/title cross as owned strings.
        self.send_command(CommandKind::AddSubtitleFile {
            path: path.to_path_buf(),
            lang: lang.map(str::to_owned),
            title: title.map(str::to_owned),
        })
    }
    fn select_audio_track(&mut self, id: Option<i64>) -> Result<(), EngineError> {
        self.send_command(CommandKind::SelectAudioTrack(id))
    }
    fn select_subtitle_track(&mut self, id: Option<i64>) -> Result<(), EngineError> {
        // Forwarded as its own command; the engine's sid path
        // never touches aid (SPI-07).
        self.send_command(CommandKind::SelectSubtitleTrack(id))
    }
    // Synchronous, like track selection: `Player::set_subtitle_sync`
    // / `set_audio_delay` record the correction in the snapshot
    // on `Ok` and roll the delay half back when the speed half
    // fails — both only honest if `Ok` means mpv applied it,
    // not merely queued it (challenge P2-11). User-paced, so
    // waiting for the reply cannot stall a slider drag loop.
    fn set_sub_delay(&mut self, delay_secs: f64) -> Result<(), EngineError> {
        self.send_command(CommandKind::SetSubDelay(delay_secs))
    }
    fn set_sub_scale(&mut self, scale: f64) -> Result<(), EngineError> {
        self.send_command(CommandKind::SetSubScale(scale))
    }
    fn set_sub_speed(&mut self, speed: f64) -> Result<(), EngineError> {
        self.send_command(CommandKind::SetSubSpeed(speed))
    }
    fn set_audio_delay(&mut self, delay_secs: f64) -> Result<(), EngineError> {
        self.send_command(CommandKind::SetAudioDelay(delay_secs))
    }
    fn set_subtitle_codepage(&mut self, encoding: SubtitleEncoding) -> Result<(), EngineError> {
        // Synchronous: the caller issues this immediately
        // before `sub-add` and must know it landed (FIFO alone
        // would order it, but a queued failure would surface
        // only after the mojibake subtitle was already added).
        self.send_command(CommandKind::SetSubtitleCodepage(encoding))
    }
    fn set_software_decode(&mut self) -> Result<(), EngineError> {
        self.send_command(CommandKind::SetSoftwareDecode)
    }
    fn stop(&mut self) -> Result<(), EngineError> {
        self.send_command_async(CommandKind::Stop)
    }
    fn shutdown(&mut self) -> Result<(), EngineError> {
        let timeout = self.config.shutdown_timeout;
        match self.shutdown_timeout(timeout) {
            ShutdownOutcome::Joined | ShutdownOutcome::AlreadyShutdown => Ok(()),
            ShutdownOutcome::TimedOutDetached => Err(EngineError::CommandFailed(
                "player thread did not shut down in time and was detached".to_owned(),
            )),
        }
    }
    fn poll_event(&mut self) -> Option<EngineEvent> {
        self.reconcile_outstanding();
        self.next_event()
    }
    fn discard_pending_events(&mut self) {
        // On-thread operation (P0-1), not just a UI-channel
        // drain: the thread bumps the generation, clears its
        // held pending queue and the engine's queue, and seals
        // delivery until the next load — atomically with
        // respect to pumping, since pumping happens on that
        // same thread. Fire-and-forget (P1-3) so reload never
        // blocks behind a wedged engine: FIFO ordering keeps
        // the discard ahead of any later load, the handle
        // generation bumps immediately so already-queued stale
        // events drop, and the load's own hygiene is the
        // backstop.
        let _ = self.send_command_async(CommandKind::DiscardPending);
    }
    fn track_list(&self) -> &[TrackInfo] {
        // Last published snapshot; refreshed by snapshot().
        // (The authoritative live list is on the player thread;
        // TracksChanged events carry updates to Player.)
        match &self.last_snapshot {
            Some(snapshot) => &snapshot.tracks,
            None => &[],
        }
    }
    fn hwdec_current(&self) -> Option<&str> {
        self.last_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.hwdec_current.as_deref())
    }
}

#[allow(clippy::too_many_arguments)]
fn run_player_thread<F>(
    factory: F,
    startup_tx: mpsc::SyncSender<Option<UnavailableCause>>,
    command_rx: mpsc::Receiver<Command>,
    event_tx: mpsc::SyncSender<(u64, EngineEvent)>,
    snapshot_tx: mpsc::SyncSender<EngineSnapshot>,
    done_tx: mpsc::SyncSender<()>,
    shared: Arc<Shared>,
    poll_interval: Duration,
) where
    F: FnOnce() -> EngineFactoryOutcome,
{
    // Exit guard first (P1-4/P1-5): declared before the engine
    // so on any unwind the engine drops first, then the guard
    // hands over held critical events, appends a terminal
    // Error if panicking, marks alive=false, releases the
    // default-engine slot, and signals done. No exit path —
    // clean, panic in poll/publish/execute, disconnect — can
    // skip it, so `is_alive` and shutdown never lie.
    let _exit_guard = ExitGuard {
        shared: Arc::clone(&shared),
        done_tx: Some(done_tx),
    };
    // Engine creation happens here, on the player thread. A
    // panicking factory degrades to unavailable, never a dead
    // handle with no explanation.
    let outcome = catch_unwind(AssertUnwindSafe(factory)).unwrap_or_else(|_| {
        crate::factory::or_unavailable::<crate::UnavailableEngine>(Err(EngineError::Unavailable(
            UnavailableCause::InitFailed.reason("engine factory panicked"),
        )))
    });
    let _ = startup_tx.send(outcome.unavailable_cause);
    let mut engine = outcome.engine;

    let mut events = EventGate::default();
    let mut commands_processed: u64 = 0;
    let mut last_published: Option<EngineSnapshot> = None;
    // A panicked engine is never touched again (P1-5 repro4b:
    // the final drain must not re-pump it); exit goes straight
    // to handover + destroy.
    let mut panicked = false;

    // Publish the startup snapshot so snapshot() is meaningful
    // immediately (empty tracks / unknown hwdec for a fresh or
    // unavailable engine — honest, not fabricated). Guarded:
    // track_list/hwdec_current are engine code and can panic.
    if !guarded(&shared, || {
        publish_snapshot(
            &*engine,
            &snapshot_tx,
            &shared,
            commands_processed,
            &mut last_published,
            true,
        )
    }) {
        panicked = true;
    }

    let mut exit = panicked;
    while !exit {
        match command_rx.recv_timeout(poll_interval) {
            Ok(command) => {
                let is_shutdown = matches!(command.kind, CommandKind::Shutdown);
                if command.cancelled.load(Ordering::SeqCst) {
                    // Caller timed out while this was still
                    // queued: do not execute it (P0-2). Reply
                    // anyway so outstanding tracking reconciles.
                    let _ = command.reply.send(CommandReply {
                        result: Err(EngineError::CommandFailed(
                            "player command cancelled after timeout".to_owned(),
                        )),
                        generation: events.generation,
                    });
                    continue;
                }
                // Generation hygiene (P0-1), on-thread and
                // atomic with respect to pumping:
                // - Discard/Stop: bump, clear held pending,
                //   seal delivery until the next load.
                // - Reload without a prior discard: bump +
                //   clear before the engine replaces the
                //   file. The first load keeps generation 0 so
                //   pre-queued confirmations (fake drivers)
                //   are not invalidated — there is no previous
                //   title they could be stale from.
                let is_load = matches!(command.kind, CommandKind::Load { .. });
                let was_sealed = events.sealed;
                match command.kind {
                    CommandKind::DiscardPending | CommandKind::Stop => {
                        events.bump_and_seal(&mut lock(&shared.pending));
                    }
                    CommandKind::Load { .. } if events.has_loaded && !events.sealed => {
                        events.generation += 1;
                        lock(&shared.pending).clear();
                    }
                    _ => {}
                }
                shared.generation.store(events.generation, Ordering::SeqCst);
                commands_processed += 1;
                let result = catch_unwind(AssertUnwindSafe(|| execute(&mut *engine, command.kind)));
                match result {
                    Ok(result) => {
                        if is_load {
                            if result.is_ok() {
                                // Suppress pre-FileLoaded stale
                                // events only when there was a
                                // previous title (or a discard/
                                // stop sealed us): the first load
                                // has nothing stale to suppress.
                                events.awaiting_file_loaded = events.has_loaded || was_sealed;
                                events.sealed = false;
                                events.has_loaded = true;
                            } else {
                                // Failed load: the previous file
                                // must not keep reporting behind
                                // the caller's Error. Seal until
                                // the next load; the caller's
                                // stop queues behind us anyway.
                                events.sealed = true;
                                events.awaiting_file_loaded = false;
                                lock(&shared.pending).clear();
                            }
                        }
                        // Flush events the command generated
                        // before replying, so a caller that polls
                        // immediately after sees them. Guarded
                        // (P1-5): a poll/publish panic still
                        // replies to this command, then exits.
                        let pumped = guarded(&shared, || {
                            pump_events(&mut *engine, &event_tx, &shared, &mut events)
                        });
                        let published = pumped
                            && guarded(&shared, || {
                                publish_snapshot(
                                    &*engine,
                                    &snapshot_tx,
                                    &shared,
                                    commands_processed,
                                    &mut last_published,
                                    false,
                                )
                            });
                        let _ = command.reply.send(CommandReply {
                            result,
                            generation: events.generation,
                        });
                        if !published {
                            panicked = true;
                            exit = true;
                        }
                    }
                    Err(_panic) => {
                        let _ = command.reply.send(CommandReply {
                            result: Err(EngineError::CommandFailed(
                                "player engine panicked; thread exiting".to_owned(),
                            )),
                            generation: events.generation,
                        });
                        set_pending_error(&shared);
                        panicked = true;
                        exit = true;
                    }
                }
                if is_shutdown {
                    exit = true;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let pumped = guarded(&shared, || {
                    pump_events(&mut *engine, &event_tx, &shared, &mut events)
                });
                let published = pumped
                    && guarded(&shared, || {
                        publish_snapshot(
                            &*engine,
                            &snapshot_tx,
                            &shared,
                            commands_processed,
                            &mut last_published,
                            false,
                        )
                    });
                if !published {
                    panicked = true;
                    exit = true;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // Handle dropped without an explicit shutdown
                // command (or after one timed out and the queue
                // drained): shut the engine down here, on-thread.
                if catch_unwind(AssertUnwindSafe(|| engine.shutdown())).is_err() {
                    set_pending_error(&shared);
                    panicked = true;
                }
                exit = true;
            }
        }
    }

    // Final drain (unless the engine panicked — never touch it
    // again), then destroy the engine on this thread. Held
    // critical events that cannot flush into the full event
    // channel are handed to the handle by the exit guard
    // (P1-4), not abandoned; `alive=false`, the default-slot
    // release, and `done` all happen in the guard, after the
    // engine is destroyed.
    if !panicked {
        let _ = guarded(&shared, || {
            pump_events(&mut *engine, &event_tx, &shared, &mut events)
        });
    }
    if catch_unwind(AssertUnwindSafe(|| drop(engine))).is_err() {
        set_pending_error(&shared);
    }
    // Final snapshot (alive=false) from the last published
    // truth; the engine is gone, so do not query it again.
    let mut final_snapshot = last_published.unwrap_or_default();
    final_snapshot.alive = false;
    final_snapshot.dropped_events = shared.dropped_events.load(Ordering::SeqCst);
    final_snapshot.commands_processed = commands_processed;
    let _ = snapshot_tx.try_send(final_snapshot);
    // _exit_guard drops here: handover, alive=false, done.
}

/// Record the terminal panic error for the exit guard to append
/// after handed-over pending events (first one wins).
fn set_pending_error(shared: &Shared) {
    let mut slot = lock(&shared.pending_error);
    if slot.is_none() {
        *slot = Some("playback engine failed unexpectedly".to_owned());
    }
}

/// Run engine-adjacent code (`poll_event`, `track_list`,
/// `hwdec_current`) under `catch_unwind` (P1-5). Returns false
/// on panic and records the terminal error; the caller exits
/// without touching the engine again.
fn guarded(shared: &Shared, f: impl FnOnce()) -> bool {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(()) => true,
        Err(_panic) => {
            set_pending_error(shared);
            false
        }
    }
}

/// Owns thread-exit reporting on every path (P1-4/P1-5).
struct ExitGuard {
    shared: Arc<Shared>,
    done_tx: Option<mpsc::SyncSender<()>>,
}

impl Drop for ExitGuard {
    fn drop(&mut self) {
        // Hand held critical events to the handle in order,
        // then the terminal error if any (recorded, or this
        // drop is itself an unwind). They drain via
        // poll_event/drain_events after the event channel, so
        // shutdown cannot silently abandon Ended/Error behind
        // a full channel while the consumer is blocked in
        // shutdown_timeout (P1-4). Delivered, not dropped, so
        // dropped_events is not incremented for them.
        {
            let mut pending = lock(&self.shared.pending);
            let mut final_events = lock(&self.shared.final_events);
            final_events.extend(pending.drain(..));
            let error = lock(&self.shared.pending_error).take().or_else(|| {
                std::thread::panicking().then(|| "playback engine failed unexpectedly".to_owned())
            });
            if let Some(error) = error {
                let generation = self.shared.generation.load(Ordering::SeqCst);
                final_events.push_back((generation, EngineEvent::Error(error)));
            }
        }
        // Only now — engine already destroyed — report dead and
        // release the default-engine slot, so a replacement
        // spawn cannot overlap a dying engine (P1-3).
        self.shared.alive.store(false, Ordering::SeqCst);
        if self.shared.holds_default_slot {
            DEFAULT_ENGINE_ACTIVE.store(false, Ordering::SeqCst);
        }
        if let Some(done_tx) = self.done_tx.take() {
            let _ = done_tx.send(());
        }
    }
}

/// Event-generation state owned by the player thread (P0-1).
#[derive(Default)]
struct EventGate {
    generation: u64,
    has_loaded: bool,
    /// Discard/stop/failed-load seal: pumped events are
    /// dropped until the next load executes. Anything the
    /// engine reports in this window belongs to the previous
    /// title by definition — there is no current one.
    sealed: bool,
    /// A reload executed; drop events preceding the new
    /// `FileLoaded` (old-file `Ended`/`Position`/`Paused`/…
    /// generated during loadfile replace). `Error`/`Shutdown`
    /// may legitimately precede `FileLoaded`, and
    /// `hwdec-current` is a decoder property, not a file
    /// property, so those are delivered.
    awaiting_file_loaded: bool,
}

impl EventGate {
    fn bump_and_seal(&mut self, pending: &mut VecDeque<(u64, EngineEvent)>) {
        self.generation += 1;
        pending.clear();
        self.sealed = true;
        self.awaiting_file_loaded = false;
    }

    /// Whether `event` may be delivered now; updates the gate
    /// for terminal/pre-load events. Stale drops here are
    /// intentional hygiene, not flood loss, so they are not
    /// counted in `dropped_events`.
    fn admit(&mut self, event: &EngineEvent) -> bool {
        if self.sealed {
            return false;
        }
        if self.awaiting_file_loaded {
            match event {
                EngineEvent::FileLoaded { .. } => {
                    self.awaiting_file_loaded = false;
                }
                EngineEvent::Error(_) => {
                    // This load failed terminally; seal so the
                    // failed file cannot keep reporting.
                    self.awaiting_file_loaded = false;
                    self.sealed = true;
                }
                EngineEvent::Shutdown | EngineEvent::HwdecCurrentChanged(_) => {}
                _ => return false,
            }
        }
        true
    }
}

/// Move engine events into the bounded event channel, holding
/// critical events in `pending` while the channel is full and
/// dropping/coalescing droppable ones (counted). Events are
/// tagged with the current generation; stale events (sealed,
/// or pre-`FileLoaded` after a reload) are dropped here and
/// any already in the UI channel are dropped by the handle.
fn pump_events(
    engine: &mut dyn MpvEngine,
    event_tx: &mpsc::SyncSender<(u64, EngineEvent)>,
    shared: &Shared,
    gate: &mut EventGate,
) {
    // Held in Shared so the exit guard can hand them over on
    // any exit path (P1-4). Only this thread locks it during
    // the loop; a poll panic poisons it and the guard recovers
    // the contents via `lock`.
    let mut pending_guard = lock(&shared.pending);
    let pending = &mut *pending_guard;
    // Flush held critical events first (order preserved).
    // Held events were admitted when pumped; if the gate has
    // since sealed, pending was cleared at seal time.
    while let Some(event) = pending.front() {
        match event_tx.try_send(event.clone()) {
            Ok(()) => {
                pending.pop_front();
            }
            Err(mpsc::TrySendError::Full(_)) => break,
            Err(mpsc::TrySendError::Disconnected(_)) => {
                // Consumer is gone; count the abandonment.
                shared
                    .dropped_events
                    .fetch_add(pending.len() as u64, Ordering::SeqCst);
                pending.clear();
                return;
            }
        }
    }
    for _ in 0..MAX_EVENTS_PER_PUMP {
        let Some(event) = engine.poll_event() else {
            break;
        };
        if !gate.admit(&event) {
            continue;
        }
        let tagged = (gate.generation, event);
        if !pending.is_empty() {
            // Preserve ordering behind held critical events.
            hold_event(tagged, shared, pending);
            continue;
        }
        match event_tx.try_send(tagged) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(tagged)) => hold_event(tagged, shared, pending),
            Err(mpsc::TrySendError::Disconnected(_)) => return,
        }
    }
}

fn hold_event(
    tagged: (u64, EngineEvent),
    shared: &Shared,
    pending: &mut VecDeque<(u64, EngineEvent)>,
) {
    if is_droppable(&tagged.1) {
        // Coalesce: a newer position/buffering report replaces
        // any held older one; if none is held it is simply
        // dropped under flood. Either way the loss is counted.
        pending.retain(|held| !is_droppable(&held.1));
        shared.dropped_events.fetch_add(1, Ordering::SeqCst);
        if pending.len() < MAX_PENDING_EVENTS {
            pending.push_back(tagged);
        }
        return;
    }
    if pending.len() >= MAX_PENDING_EVENTS {
        // Pathological critical-event flood: drop oldest,
        // counted in the snapshot. Bounded beats perfect.
        pending.pop_front();
        shared.dropped_events.fetch_add(1, Ordering::SeqCst);
    }
    pending.push_back(tagged);
}

fn publish_snapshot(
    engine: &dyn MpvEngine,
    snapshot_tx: &mpsc::SyncSender<EngineSnapshot>,
    shared: &Shared,
    commands_processed: u64,
    last_published: &mut Option<EngineSnapshot>,
    force: bool,
) {
    let snapshot = EngineSnapshot {
        tracks: engine.track_list().to_vec(),
        selection: TrackSelection::from_tracks(engine.track_list()),
        hwdec_current: engine.hwdec_current().map(str::to_owned),
        dropped_events: shared.dropped_events.load(Ordering::SeqCst),
        commands_processed,
        alive: shared.alive.load(Ordering::SeqCst),
    };
    if !force && last_published.as_ref() == Some(&snapshot) {
        return;
    }
    // Bounded + latest-wins: a full snapshot queue means the
    // consumer is behind; dropping this one is safe because the
    // next change (or forced final) republishes current truth.
    // Note commands_processed changes make snapshots differ
    // after every command, which is intentional (liveness).
    if snapshot_tx.try_send(snapshot.clone()).is_ok() {
        *last_published = Some(snapshot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::FakeEngine;
    use crate::tracks::TrackKind;
    use std::sync::Barrier;
    use std::time::Instant;

    fn wait_for_event(engine: &mut ThreadedEngine) -> EngineEvent {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(event) = engine.poll_event() {
                return event;
            }
            assert!(Instant::now() < deadline, "timed out waiting for event");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn fake_engine_commands_events_and_snapshot_cross_the_thread() {
        // Mock engine on the player thread; no real decoding.
        let mut fake = FakeEngine::new();
        let mut audio = TrackInfo::new(2, TrackKind::Audio, "aac");
        audio.selected = true;
        fake.set_track_list(vec![
            audio,
            TrackInfo::new(3, TrackKind::Subtitle, "subrip"),
        ]);
        fake.set_hwdec_current(Some("d3d11va"));
        let mut engine = ThreadedEngine::spawn(fake);

        // Startup events + snapshot arrive over the channels.
        assert!(matches!(
            wait_for_event(&mut engine),
            EngineEvent::TracksChanged(_)
        ));
        assert_eq!(
            wait_for_event(&mut engine),
            EngineEvent::HwdecCurrentChanged(Some("d3d11va".to_owned()))
        );
        let snapshot = engine.snapshot().expect("startup snapshot");
        assert!(snapshot.alive);
        assert_eq!(snapshot.tracks.len(), 2);
        assert_eq!(snapshot.selection.audio, Some(2));
        assert_eq!(snapshot.hwdec_current.as_deref(), Some("d3d11va"));

        // Subtitle selection crosses the thread and never
        // disturbs the audio selection in the readback.
        engine.select_subtitle_track(Some(3)).unwrap();
        assert!(matches!(
            wait_for_event(&mut engine),
            EngineEvent::TracksChanged(_)
        ));
        let snapshot = engine.snapshot().expect("snapshot after sid");
        assert_eq!(snapshot.selection.audio, Some(2));
        assert_eq!(snapshot.selection.subtitle, Some(3));
        assert!(snapshot.commands_processed >= 1);

        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
        assert!(!engine.is_alive());
        // Commands after shutdown fail honestly, never hang.
        assert!(engine.pause().is_err());
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::AlreadyShutdown
        );
    }

    #[test]
    fn unavailable_engine_through_thread_keeps_cause() {
        let (mut engine, cause) = ThreadedEngine::spawn_factory(|| {
            crate::factory::or_unavailable::<FakeEngine>(Err(EngineError::Unavailable(
                UnavailableCause::LibraryMissing.reason("libmpv-2.dll"),
            )))
        });
        assert_eq!(cause, Some(UnavailableCause::LibraryMissing));
        // Load stays synchronous: unavailable surfaces directly.
        match engine.load(&gated_stream(), 0.0) {
            Err(EngineError::Unavailable(reason)) => {
                assert!(reason.contains("dll-missing"), "{reason}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
        // Pause is fire-and-forget (P1-3): queued Ok, failure
        // surfaces via take_command_error, never silently.
        engine.pause().expect("pause queues");
        wait_until("async unavailable pause reported", || {
            matches!(
                engine.take_command_error(),
                Some(EngineError::Unavailable(_))
            )
        });
        assert!(engine.set_volume(40.0).is_ok());
        // Delay/drift are synchronous (P2-11): the caller
        // records the correction as applied on `Ok`, so the
        // failure must come back here, not via the async
        // error slot after the snapshot already claimed it.
        assert!(matches!(
            engine.set_sub_delay(0.5),
            Err(EngineError::Unavailable(_))
        ));
        assert!(matches!(
            engine.set_sub_speed(1.042_708),
            Err(EngineError::Unavailable(_))
        ));
        assert!(matches!(
            engine.set_audio_delay(0.25),
            Err(EngineError::Unavailable(_))
        ));
        let snapshot = engine.snapshot().expect("startup snapshot");
        assert!(snapshot.tracks.is_empty());
        assert_eq!(snapshot.hwdec_current, None);
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
    }

    #[test]
    fn spawn_default_falls_back_honestly_without_dll_or_feature() {
        // No DLL beside the test binary / no feature: cause must
        // be reported, handle must still work and shut down.
        let _guard = SPAWN_DEFAULT_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut engine, cause) = ThreadedEngine::spawn_default(None);
        assert!(cause.is_some(), "no real engine exists in this test");
        assert!(engine.load(&gated_stream(), 0.0).is_err());
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
    }

    /// Mock engine whose shutdown blocks until released:
    /// simulates mpv_terminate_destroy stuck on network I/O.
    struct BlockingShutdownEngine {
        release: Arc<Barrier>,
        exited: Arc<AtomicBool>,
    }

    impl MpvEngine for BlockingShutdownEngine {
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
        fn add_subtitle_file(&mut self, _p: &Path) -> Result<(), EngineError> {
            Ok(())
        }
        fn stop(&mut self) -> Result<(), EngineError> {
            Ok(())
        }
        fn shutdown(&mut self) -> Result<(), EngineError> {
            self.release.wait();
            Ok(())
        }
        fn poll_event(&mut self) -> Option<EngineEvent> {
            None
        }
    }

    impl Drop for BlockingShutdownEngine {
        fn drop(&mut self) {
            self.exited.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn shutdown_timeout_detaches_instead_of_hanging() {
        let release = Arc::new(Barrier::new(2));
        let exited = Arc::new(AtomicBool::new(false));
        let mut engine = ThreadedEngine::spawn(BlockingShutdownEngine {
            release: Arc::clone(&release),
            exited: Arc::clone(&exited),
        });
        let started = Instant::now();
        let outcome = engine.shutdown_timeout(Duration::from_millis(150));
        assert_eq!(outcome, ShutdownOutcome::TimedOutDetached);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "shutdown must respect its timeout"
        );
        assert!(engine.pause().is_err());
        // Detached thread still owns the engine; releasing it
        // lets the thread exit and drop the engine on-thread.
        release.wait();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !exited.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "detached thread never exited");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn drop_shuts_down_cleanly() {
        let exited = Arc::new(AtomicBool::new(false));
        {
            let mut engine = ThreadedEngine::spawn(BlockingShutdownEngine {
                release: Arc::new(Barrier::new(1)),
                exited: Arc::clone(&exited),
            });
            engine.pause().unwrap();
        } // Drop: bounded shutdown + join.
        assert!(exited.load(Ordering::SeqCst));
    }

    /// Mock engine flooding position events on pause.
    struct FloodEngine {
        queued: VecDeque<EngineEvent>,
    }

    impl MpvEngine for FloodEngine {
        fn load(&mut self, _s: &GatedStream, _r: f64) -> Result<(), EngineError> {
            Ok(())
        }
        fn pause(&mut self) -> Result<(), EngineError> {
            for i in 0..5000 {
                self.queued.push_back(EngineEvent::Position {
                    position_secs: i as f64,
                    duration_secs: 5000.0,
                });
            }
            self.queued.push_back(EngineEvent::Ended);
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
        fn add_subtitle_file(&mut self, _p: &Path) -> Result<(), EngineError> {
            Ok(())
        }
        fn stop(&mut self) -> Result<(), EngineError> {
            Ok(())
        }
        fn shutdown(&mut self) -> Result<(), EngineError> {
            Ok(())
        }
        fn poll_event(&mut self) -> Option<EngineEvent> {
            self.queued.pop_front()
        }
    }

    #[test]
    fn event_flood_is_bounded_counted_and_critical_events_survive() {
        let config = PlayerThreadConfig {
            event_capacity: 8,
            ..PlayerThreadConfig::default()
        };
        let mut engine = ThreadedEngine::spawn_with_config(
            FloodEngine {
                queued: VecDeque::new(),
            },
            config,
        );
        // Nobody drains events while the flood happens; the
        // command still replies and the thread stays responsive.
        engine.pause().unwrap();
        engine.resume().unwrap();
        // Fire-and-forget (P1-3): wait for the thread to process
        // the flood before checking the drop counter.
        wait_until("flood drops counted", || engine.dropped_events() > 0);
        // Drain: bounded channel + held critical event. Ended
        // must eventually arrive despite 5000 positions.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_ended = false;
        let mut drained = 0usize;
        while Instant::now() < deadline && !saw_ended {
            for event in engine.drain_events(64) {
                drained += 1;
                if event == EngineEvent::Ended {
                    saw_ended = true;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(saw_ended, "critical Ended event lost in flood");
        assert!(drained < 5000, "queue must be bounded, drained {drained}");
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
    }

    #[test]
    fn blocked_engine_commands_stay_bounded() {
        // Block the thread inside shutdown, then fill the tiny
        // command queue: the next command must fail boundedly
        // (queue-full / timeout), never block the caller.
        let release = Arc::new(Barrier::new(2));
        let config = PlayerThreadConfig {
            command_capacity: 1,
            command_timeout: Duration::from_millis(200),
            shutdown_timeout: Duration::from_millis(200),
            ..PlayerThreadConfig::default()
        };
        let mut engine = ThreadedEngine::spawn_with_config(
            BlockingShutdownEngine {
                release: Arc::clone(&release),
                exited: Arc::new(AtomicBool::new(false)),
            },
            config,
        );
        // Occupy the thread: shutdown command blocks inside the
        // mock engine. Send it via a raw command path that does
        // not wait for shutdown semantics.
        let started = Instant::now();
        let _ = engine.send_command(CommandKind::Shutdown);
        // Thread is now blocked (or about to be); a
        // latency-tolerant command queues without blocking
        // (P1-3), and a synchronous one times out boundedly
        // (queue full here) instead of hanging.
        engine.pause().expect("pause queues behind blocked thread");
        assert!(engine.select_audio_track(Some(1)).is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
        release.wait();
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
    }

    #[test]
    fn player_state_machine_runs_over_threaded_fake() {
        use crate::state::{NoopProgressSink, Player, PlayerState, QueueItem};
        use lighthouse_addon::Stream;
        let stream: Stream =
            serde_json::from_str(r#"{"url":"https://cdn.example.org/movie.mkv"}"#).unwrap();
        let gated = GatedStream::from_stream(&stream, None).unwrap();

        let mut fake = FakeEngine::new();
        fake.push_event(EngineEvent::FileLoaded {
            duration_secs: 3600.0,
        });
        fake.push_event(EngineEvent::PlaybackStarted);
        let threaded = ThreadedEngine::spawn(fake);
        let mut player = Player::new(threaded, NoopProgressSink);
        player
            .load(QueueItem::new("tt1", "Movie"), &gated, 0.0)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while player.state() != &PlayerState::Playing {
            player.poll();
            assert!(Instant::now() < deadline, "never reached Playing");
            std::thread::sleep(Duration::from_millis(2));
        }
        player.pause().unwrap();
        player.shutdown().unwrap();
        assert!(!player.engine().is_alive());
    }

    // ---- P0-1 / P0-2 regression tests (challenge-thread) ----

    #[derive(Default)]
    struct Gate {
        open: std::sync::Mutex<bool>,
        cv: std::sync::Condvar,
    }
    impl Gate {
        fn wait(&self) {
            let mut open = self.open.lock().unwrap();
            while !*open {
                open = self.cv.wait(open).unwrap();
            }
        }
        fn open(&self) {
            *self.open.lock().unwrap() = true;
            self.cv.notify_all();
        }
    }

    #[derive(Default)]
    struct ScriptState {
        events: VecDeque<EngineEvent>,
        commands: Vec<&'static str>,
        playing: bool,
        returned_events: usize,
        loads: usize,
        panic_poll: bool,
        panic_track_list: bool,
    }

    struct ScriptEngine {
        state: Arc<std::sync::Mutex<ScriptState>>,
        gate_pause: Option<Arc<Gate>>,
        gate_load: Option<Arc<Gate>>,
        /// Events queued inside the second `load` (simulating
        /// old-file events generated during loadfile replace,
        /// then the new file's own confirmations).
        second_load_events: Vec<EngineEvent>,
        panic_pause: bool,
        fail_pause: bool,
    }
    impl ScriptEngine {
        fn new(state: Arc<std::sync::Mutex<ScriptState>>) -> Self {
            Self {
                state,
                gate_pause: None,
                gate_load: None,
                second_load_events: Vec::new(),
                panic_pause: false,
                fail_pause: false,
            }
        }
        fn record(&self, name: &'static str) {
            self.state.lock().unwrap().commands.push(name);
        }
    }
    impl MpvEngine for ScriptEngine {
        fn load(&mut self, _s: &GatedStream, _r: f64) -> Result<(), EngineError> {
            self.record("load-started");
            if let Some(gate) = &self.gate_load {
                gate.wait();
            }
            let mut st = self.state.lock().unwrap();
            st.loads += 1;
            st.events.clear(); // engine load contract
            st.playing = true;
            if st.loads == 2 {
                st.events.extend(self.second_load_events.iter().cloned());
            }
            drop(st);
            self.record("load");
            Ok(())
        }
        fn pause(&mut self) -> Result<(), EngineError> {
            self.record("pause-started");
            if let Some(gate) = &self.gate_pause {
                gate.wait();
            }
            if self.panic_pause {
                // Final drain must not re-pump this engine.
                self.state.lock().unwrap().panic_poll = true;
                panic!("scripted pause panic");
            }
            if self.fail_pause {
                return Err(EngineError::CommandFailed("scripted pause failure".into()));
            }
            self.record("pause");
            Ok(())
        }
        fn resume(&mut self) -> Result<(), EngineError> {
            self.record("resume");
            Ok(())
        }
        fn seek_to(&mut self, _p: f64) -> Result<(), EngineError> {
            self.record("seek");
            Ok(())
        }
        fn set_volume(&mut self, _v: f64) -> Result<(), EngineError> {
            self.record("volume");
            Ok(())
        }
        fn select_audio_track(&mut self, _id: Option<i64>) -> Result<(), EngineError> {
            self.record("select-audio");
            Ok(())
        }
        fn set_muted(&mut self, _m: bool) -> Result<(), EngineError> {
            Ok(())
        }
        fn set_speed(&mut self, _s: f64) -> Result<(), EngineError> {
            Ok(())
        }
        fn add_subtitle_file(&mut self, _p: &Path) -> Result<(), EngineError> {
            Ok(())
        }
        fn stop(&mut self) -> Result<(), EngineError> {
            let mut st = self.state.lock().unwrap();
            st.playing = false;
            st.events.clear();
            drop(st);
            self.record("stop");
            Ok(())
        }
        fn shutdown(&mut self) -> Result<(), EngineError> {
            self.record("shutdown");
            Ok(())
        }
        fn poll_event(&mut self) -> Option<EngineEvent> {
            if self.state.lock().unwrap().panic_poll {
                panic!("scripted poll panic");
            }
            let mut st = self.state.lock().unwrap();
            let event = st.events.pop_front();
            if event.is_some() {
                st.returned_events += 1;
            }
            event
        }
        fn discard_pending_events(&mut self) {
            self.state.lock().unwrap().events.clear();
            self.record("discard");
        }
        fn track_list(&self) -> &[TrackInfo] {
            if self.state.lock().unwrap().panic_track_list {
                panic!("scripted track_list panic");
            }
            &[]
        }
    }

    fn script_config() -> PlayerThreadConfig {
        PlayerThreadConfig {
            poll_interval: Duration::from_millis(1),
            command_timeout: Duration::from_millis(500),
            shutdown_timeout: Duration::from_millis(300),
            ..PlayerThreadConfig::default()
        }
    }
    fn gated_stream() -> GatedStream {
        let stream: lighthouse_addon::Stream =
            serde_json::from_str(r#"{"url":"https://cdn.example.org/movie.mkv"}"#).unwrap();
        GatedStream::from_stream(&stream, None).unwrap()
    }
    fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !f() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    fn push_events(state: &Arc<std::sync::Mutex<ScriptState>>, events: &[EngineEvent]) {
        state.lock().unwrap().events.extend(events.iter().cloned());
    }
    fn script_commands(state: &Arc<std::sync::Mutex<ScriptState>>) -> Vec<&'static str> {
        state.lock().unwrap().commands.clone()
    }

    #[test]
    fn stale_pending_ended_does_not_end_next_title() {
        // P0-1 repro1: Position fills the 1-slot channel, Ended
        // is held in the thread's pending queue; load(B) must
        // not apply A's Ended to B.
        use crate::state::{NoopProgressSink, Player, PlayerState, QueueItem};
        let state = Arc::new(std::sync::Mutex::new(ScriptState::default()));
        let mut cfg = script_config();
        cfg.event_capacity = 1;
        let threaded = ThreadedEngine::spawn_with_config(ScriptEngine::new(state.clone()), cfg);
        let mut player = Player::new(threaded, NoopProgressSink);
        player
            .load(QueueItem::new("tt1", "A"), &gated_stream(), 0.0)
            .unwrap();
        push_events(
            &state,
            &[
                EngineEvent::Position {
                    position_secs: 3500.0,
                    duration_secs: 3600.0,
                },
                EngineEvent::Ended,
            ],
        );
        wait_until("both events pumped", || {
            state.lock().unwrap().returned_events >= 2
        });
        player
            .load(QueueItem::new("tt2", "B"), &gated_stream(), 0.0)
            .unwrap();
        player.poll();
        assert_eq!(player.state(), &PlayerState::Loading);
        player.shutdown().unwrap();
    }

    #[test]
    fn discard_seals_old_events_until_next_load_and_direct_reload_is_clean() {
        // P0-1: discard is an on-thread operation clearing
        // channel (by generation), pending, and engine queue;
        // old-title events generated after discard but before
        // the next load are dropped, not retagged. A direct
        // reload without discard is likewise clean.
        let state = Arc::new(std::sync::Mutex::new(ScriptState::default()));
        let mut cfg = script_config();
        cfg.event_capacity = 1;
        let mut engine = ThreadedEngine::spawn_with_config(ScriptEngine::new(state.clone()), cfg);
        engine.load(&gated_stream(), 0.0).unwrap();
        push_events(
            &state,
            &[
                EngineEvent::Position {
                    position_secs: 10.0,
                    duration_secs: 100.0,
                },
                EngineEvent::Ended,
            ],
        );
        wait_until("pumped", || state.lock().unwrap().returned_events >= 2);
        engine.discard_pending_events();
        // Discard is queued (P1-3); wait for it to execute
        // on-thread, then the old title keeps generating.
        wait_until("discard executed", || {
            script_commands(&state).contains(&"discard")
        });
        push_events(&state, &[EngineEvent::Paused]);
        wait_until("paused pumped", || {
            state.lock().unwrap().returned_events >= 3
        });
        engine.load(&gated_stream(), 0.0).unwrap();
        assert_eq!(
            engine.poll_event(),
            None,
            "stale event survived discard+load"
        );

        // Direct reload, no discard: pending Ended must not leak.
        push_events(
            &state,
            &[
                EngineEvent::Position {
                    position_secs: 90.0,
                    duration_secs: 100.0,
                },
                EngineEvent::Ended,
            ],
        );
        wait_until("pumped again", || {
            state.lock().unwrap().returned_events >= 5
        });
        engine.load(&gated_stream(), 0.0).unwrap();
        assert_eq!(
            engine.poll_event(),
            None,
            "stale event survived direct reload"
        );
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
    }

    #[test]
    fn old_file_ended_during_load_dropped_new_file_events_delivered() {
        // P0-1 repro1b: Ended generated during loadfile replace
        // (before the new FileLoaded) is stale; the new file's
        // FileLoaded/PlaybackStarted, and a later real Ended,
        // are delivered.
        let state = Arc::new(std::sync::Mutex::new(ScriptState::default()));
        let mut script = ScriptEngine::new(state.clone());
        script.second_load_events = vec![
            EngineEvent::Ended,
            EngineEvent::Position {
                position_secs: 3500.0,
                duration_secs: 3600.0,
            },
            EngineEvent::FileLoaded {
                duration_secs: 7200.0,
            },
            EngineEvent::PlaybackStarted,
        ];
        let mut engine = ThreadedEngine::spawn_with_config(script, script_config());
        engine.load(&gated_stream(), 0.0).unwrap();
        engine.discard_pending_events();
        engine.load(&gated_stream(), 0.0).unwrap();
        assert_eq!(
            engine.poll_event(),
            Some(EngineEvent::FileLoaded {
                duration_secs: 7200.0
            })
        );
        assert_eq!(engine.poll_event(), Some(EngineEvent::PlaybackStarted));
        push_events(&state, &[EngineEvent::Ended]);
        assert_eq!(wait_for_event(&mut engine), EngineEvent::Ended);
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
    }

    #[test]
    fn queued_pause_resume_stop_execute_after_engine_recovers() {
        // P0-2 repro2, now via P1-3 queueing: a blocked pause
        // neither blocks the caller nor wedges later commands.
        let state = Arc::new(std::sync::Mutex::new(ScriptState::default()));
        let gate = Arc::new(Gate::default());
        let mut script = ScriptEngine::new(state.clone());
        script.gate_pause = Some(gate.clone());
        let mut cfg = script_config();
        cfg.command_timeout = Duration::from_millis(100);
        let mut engine = ThreadedEngine::spawn_with_config(script, cfg);
        engine.pause().expect("pause queues");
        gate.open();
        wait_until("pause executed", || {
            script_commands(&state).contains(&"pause")
        });
        engine.resume().expect("resume after recovery");
        engine.stop().expect("stop after recovery");
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
    }

    #[test]
    fn timed_out_queued_command_is_cancelled_before_execution() {
        // P0-2: a command that times out while still queued
        // behind a blocked one must not execute later; the
        // already-executing one cannot be cancelled.
        let state = Arc::new(std::sync::Mutex::new(ScriptState::default()));
        let gate = Arc::new(Gate::default());
        let mut script = ScriptEngine::new(state.clone());
        script.gate_pause = Some(gate.clone());
        let mut cfg = script_config();
        cfg.command_timeout = Duration::from_millis(100);
        let mut engine = ThreadedEngine::spawn_with_config(script, cfg);
        engine.pause().expect("pause queues and blocks on-thread");
        // Synchronous command queued behind the blocked pause
        // times out and is cancelled before execution.
        assert!(
            engine.select_audio_track(Some(2)).is_err(),
            "select queued behind pause times out"
        );
        engine.stop().expect("stop queues behind both");
        gate.open();
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
        assert_eq!(
            script_commands(&state),
            ["pause-started", "pause", "stop", "shutdown"]
        );
    }

    #[test]
    fn timed_out_load_stop_is_queued_and_reconciles() {
        // P0-2 repro2b: Player's best-effort stop after a
        // timed-out load must queue behind the load and execute
        // after it, so the title does not play behind Error.
        use crate::state::{NoopProgressSink, Player, PlayerState, QueueItem};
        let state = Arc::new(std::sync::Mutex::new(ScriptState::default()));
        let gate = Arc::new(Gate::default());
        let mut script = ScriptEngine::new(state.clone());
        script.gate_load = Some(gate.clone());
        let mut cfg = script_config();
        cfg.command_timeout = Duration::from_millis(100);
        let threaded = ThreadedEngine::spawn_with_config(script, cfg);
        let mut player = Player::new(threaded, NoopProgressSink);
        let result = player.load(QueueItem::new("tt1", "A"), &gated_stream(), 0.0);
        assert!(result.is_err(), "load should time out");
        assert!(matches!(player.state(), PlayerState::Error(_)));
        gate.open();
        wait_until("stop reconciled late load", || {
            script_commands(&state).contains(&"stop")
        });
        player.poll();
        let st = state.lock().unwrap();
        assert!(!st.playing, "title plays behind Error: {:?}", st.commands);
        drop(st);
        player.shutdown().unwrap();
    }

    // ---- P1-3 / P1-4 / P1-5 regression tests (challenge-thread) ----

    static SPAWN_DEFAULT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn latency_tolerant_commands_do_not_block_caller() {
        // P1-3 repro6: pause/volume/seek/stop queue and return
        // immediately even while the engine is blocked; they
        // still execute in FIFO order once it unblocks.
        let state = Arc::new(std::sync::Mutex::new(ScriptState::default()));
        let gate = Arc::new(Gate::default());
        let mut script = ScriptEngine::new(state.clone());
        script.gate_pause = Some(gate.clone());
        let mut engine = ThreadedEngine::spawn_with_config(script, script_config());
        let started = Instant::now();
        engine.pause().expect("pause queues");
        engine.set_volume(40.0).expect("volume queues");
        engine.seek_to(12.0).expect("seek queues");
        engine.stop().expect("stop queues");
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "latency-tolerant commands blocked caller for {:?}",
            started.elapsed()
        );
        gate.open();
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
        assert_eq!(
            script_commands(&state),
            [
                "pause-started",
                "pause",
                "volume",
                "seek",
                "stop",
                "shutdown"
            ]
        );
    }

    #[test]
    fn async_command_failure_is_visible_not_silent() {
        let state = Arc::new(std::sync::Mutex::new(ScriptState::default()));
        let mut script = ScriptEngine::new(state);
        script.fail_pause = true;
        let mut engine = ThreadedEngine::spawn_with_config(script, script_config());
        engine.pause().expect("pause queues");
        wait_until("async failure recorded", || {
            engine.take_command_error().is_some()
        });
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
    }

    #[test]
    fn spawn_factory_timeout_is_bounded_and_abandons_engine() {
        // P1-3 repro6b: a hung factory must not hang spawn; the
        // late engine is shut down on-thread, never handed out
        // as usable, and shutdown reports Joined once it exits.
        let state = Arc::new(std::sync::Mutex::new(ScriptState::default()));
        let gate = Arc::new(Gate::default());
        let factory_state = state.clone();
        let factory_gate = gate.clone();
        let mut cfg = script_config();
        cfg.spawn_timeout = Duration::from_millis(100);
        let started = Instant::now();
        let (mut engine, cause) = ThreadedEngine::spawn_factory_with_config(
            move || {
                factory_gate.wait();
                EngineFactoryOutcome {
                    engine: Box::new(ScriptEngine::new(factory_state)),
                    unavailable_cause: None,
                    detail: None,
                }
            },
            cfg,
        );
        assert!(started.elapsed() < Duration::from_secs(1), "spawn blocked");
        assert_eq!(cause, Some(UnavailableCause::InitFailed));
        assert!(engine.is_alive(), "factory still running on-thread");
        assert!(engine.pause().is_err(), "abandoned handle refuses commands");
        gate.open();
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
        assert!(!engine.is_alive());
        assert!(script_commands(&state).contains(&"shutdown"));
    }

    #[test]
    fn spawn_default_never_runs_two_engines() {
        // P1-3: a second default engine (same wid) is refused
        // while the first thread lives; after it joins, spawn
        // works again.
        let _guard = SPAWN_DEFAULT_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut first, _) = ThreadedEngine::spawn_default(None);
        let (mut second, cause) = ThreadedEngine::spawn_default(None);
        assert_eq!(cause, Some(UnavailableCause::InitFailed));
        assert_eq!(
            second.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
        assert_eq!(
            first.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
        let (mut third, cause) = ThreadedEngine::spawn_default(None);
        assert_ne!(cause, Some(UnavailableCause::InitFailed));
        assert_eq!(
            third.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
    }

    #[test]
    fn spawn_default_invalid_wid_refused_without_claiming_slot() {
        let _guard = SPAWN_DEFAULT_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Some(0) = mpv own-window, silently un-embedded: refuse
        // honestly, and do not claim the single-engine slot, so
        // a following valid spawn is not refused as a duplicate.
        let (mut bad, cause) = ThreadedEngine::spawn_default(Some(0));
        assert_eq!(cause, Some(UnavailableCause::InitFailed));
        assert_eq!(
            bad.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
        let (mut good, cause) = ThreadedEngine::spawn_default(None);
        assert_ne!(cause, Some(UnavailableCause::InitFailed));
        assert_eq!(
            good.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
    }

    #[test]
    fn close_is_bounded_with_wedged_engine() {
        // P1-3: stop queues, drop waits only shutdown_timeout.
        let state = Arc::new(std::sync::Mutex::new(ScriptState::default()));
        let gate = Arc::new(Gate::default());
        let mut script = ScriptEngine::new(state.clone());
        script.gate_pause = Some(gate.clone());
        let mut cfg = script_config();
        cfg.shutdown_timeout = Duration::from_millis(200);
        let mut engine = ThreadedEngine::spawn_with_config(script, cfg);
        engine.pause().unwrap();
        let started = Instant::now();
        engine.stop().expect("stop queues behind wedged pause");
        drop(engine);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "close blocked for {:?}",
            started.elapsed()
        );
        gate.open();
        wait_until("detached thread shut engine down", || {
            script_commands(&state).contains(&"shutdown")
        });
    }

    #[test]
    fn shutdown_hands_over_pending_critical_events() {
        // P1-4 repro3: Ended/Error held behind a full channel
        // survive shutdown and drain afterwards, in order,
        // uncounted as dropped because they were delivered.
        let state = Arc::new(std::sync::Mutex::new(ScriptState::default()));
        let mut cfg = script_config();
        cfg.event_capacity = 1;
        let mut engine = ThreadedEngine::spawn_with_config(ScriptEngine::new(state.clone()), cfg);
        engine.load(&gated_stream(), 0.0).unwrap();
        push_events(
            &state,
            &[
                EngineEvent::Position {
                    position_secs: 3500.0,
                    duration_secs: 3600.0,
                },
                EngineEvent::Ended,
                EngineEvent::Error("terminal".into()),
            ],
        );
        wait_until("events pumped", || {
            state.lock().unwrap().returned_events >= 3
        });
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
        assert_eq!(
            engine.drain_events(16),
            [
                EngineEvent::Position {
                    position_secs: 3500.0,
                    duration_secs: 3600.0,
                },
                EngineEvent::Ended,
                EngineEvent::Error("terminal".into()),
            ]
        );
        assert_eq!(engine.dropped_events(), 0);
    }

    #[test]
    fn poll_panic_is_contained_and_reported() {
        // P1-5 repro4: poll_event panic -> Error event,
        // is_alive false, shutdown Joined (not detached).
        let state = Arc::new(std::sync::Mutex::new(ScriptState::default()));
        state.lock().unwrap().panic_poll = true;
        let mut engine =
            ThreadedEngine::spawn_with_config(ScriptEngine::new(state), script_config());
        wait_until("thread reported dead", || !engine.is_alive());
        assert!(matches!(wait_for_event(&mut engine), EngineEvent::Error(_)));
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
    }

    #[test]
    fn publish_panic_is_contained_and_reported() {
        // P1-5: track_list panic in publish_snapshot (startup).
        let state = Arc::new(std::sync::Mutex::new(ScriptState::default()));
        state.lock().unwrap().panic_track_list = true;
        let mut engine =
            ThreadedEngine::spawn_with_config(ScriptEngine::new(state), script_config());
        wait_until("thread reported dead", || !engine.is_alive());
        assert!(matches!(wait_for_event(&mut engine), EngineEvent::Error(_)));
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
    }

    #[test]
    fn execute_panic_final_drain_does_not_repanic() {
        // P1-5 repro4b: pause panics and poisons poll_event;
        // the exit path must not re-pump the panicked engine.
        let state = Arc::new(std::sync::Mutex::new(ScriptState::default()));
        let mut script = ScriptEngine::new(state);
        script.panic_pause = true;
        let mut engine = ThreadedEngine::spawn_with_config(script, script_config());
        engine.pause().expect("pause queues");
        wait_until("thread reported dead", || !engine.is_alive());
        assert!(matches!(wait_for_event(&mut engine), EngineEvent::Error(_)));
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
    }

    #[test]
    fn subtitle_lang_and_title_cross_the_thread() {
        // The metadata variant must survive the command channel
        // as owned strings and reach the on-thread engine's
        // metadata entry point — falling back to the plain add
        // anywhere in the chain would silently unlabel fetched
        // (cache-hash) subtitles. Plain adds stay plain.
        type Seen = Arc<std::sync::Mutex<Vec<(String, Option<String>, Option<String>)>>>;
        struct RecordingEngine {
            seen: Seen,
        }
        impl RecordingEngine {
            fn record(&mut self, path: &Path, lang: Option<&str>, title: Option<&str>) {
                self.seen.lock().unwrap().push((
                    path.display().to_string(),
                    lang.map(str::to_owned),
                    title.map(str::to_owned),
                ));
            }
        }
        impl MpvEngine for RecordingEngine {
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
                self.record(path, None, None);
                Ok(())
            }
            fn add_subtitle_file_with_metadata(
                &mut self,
                path: &Path,
                lang: Option<&str>,
                title: Option<&str>,
            ) -> Result<(), EngineError> {
                self.record(path, lang, title);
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

        let seen: Seen = Arc::default();
        let mut engine = ThreadedEngine::spawn(RecordingEngine { seen: seen.clone() });
        // Synchronous like the plain add: caller acts on result.
        engine
            .add_subtitle_file_with_metadata(
                Path::new("/cache/deadbeef.srt"),
                Some("fa"),
                Some("Persian (SDH)"),
            )
            .unwrap();
        engine
            .add_subtitle_file(Path::new("/subs/Movie.eng.srt"))
            .unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                (
                    "/cache/deadbeef.srt".to_owned(),
                    Some("fa".to_owned()),
                    Some("Persian (SDH)".to_owned()),
                ),
                ("/subs/Movie.eng.srt".to_owned(), None, None),
            ]
        );
        assert_eq!(
            engine.shutdown_timeout(Duration::from_secs(2)),
            ShutdownOutcome::Joined
        );
    }
}
