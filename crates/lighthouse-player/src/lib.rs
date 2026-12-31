//! Lighthouse player core (M6 spike preparation).
//!
//! Headless and UI-framework-free: a pure state machine
//! ([`Player`]), the stream gate ([`GatedStream`]) that is the
//! only way a playable source enters, and the engine boundary
//! ([`MpvEngine`]) with a fake for tests, a graceful unavailable
//! engine for a missing libmpv, and — behind the `libmpv` cargo
//! feature — the real dynamically-loaded libmpv engine. The
//! engine is owned by a dedicated player thread
//! ([`ThreadedEngine`], bounded command/event/snapshot
//! channels, bounded shutdown); [`load_default_or_unavailable`]
//! is the factory that yields the real engine or the honest
//! unavailable fallback with its classified cause.
//!
//! Non-negotiables baked in here:
//! - Only `classify_stream_for` `Playable` URLs are accepted;
//!   external/torrent/YouTube/egress-refused streams never reach
//!   an engine.
//! - Playback is engine-confirmed: `load` enters `Loading`, and
//!   `Playing` requires the engine's start event.
//! - Addon `proxyHeaders` pass an explicit allowlist; credential
//!   headers are dropped.
//! - libmpv is dynamically loaded from beside the exe and is
//!   replaceable; its absence is a graceful `Error` state, not a
//!   startup failure (see `docs/LICENSING.md` §3).
//! - Controls live in reserved bars around the video, never
//!   composited over it (overlay-over-video was rejected for the
//!   MVP; see `docs/PLAYER_SPIKE.md`).
//!
//! Default features add zero external dependencies beyond crates
//! already in the workspace. The `libmpv` feature promotes
//! `libloading` (already in `Cargo.lock` transitively, ISC) to a
//! direct optional dependency.

#[cfg(feature = "libmpv")]
pub mod companion;
mod compat;
mod encoding;
mod engine;
mod errors;
mod factory;
mod gate;
mod geometry;
#[cfg(feature = "libmpv")]
mod libmpv;
mod player_thread;
mod recovery;
mod resume;
mod state;
mod sync;
mod tracks;
#[cfg(all(windows, feature = "libmpv"))]
pub mod windows_embed;

pub use compat::{
    classify_compatibility, sanitize_hwdec_current, verify_hwdec, Compatibility, DisplayCaps,
    HdrKind, HwdecVerdict, MediaProbe,
};
pub use encoding::{
    detect_subtitle_encoding, detect_subtitle_encoding_for_language,
    resolve_declared_subtitle_encoding, resolve_subtitle_encoding, EncodingError, SubtitleEncoding,
    MAX_SUBTITLE_BYTES,
};
pub use engine::{
    EngineError, EngineEvent, EngineSlot, FakeCommand, FakeEngine, MpvEngine, UnavailableEngine,
    MAX_FAKE_COMMANDS, MAX_FAKE_EVENTS,
};
pub use errors::{
    classify_engine_error, classify_failure_message, classify_mpv_event, mpv_end_reason, mpv_event,
    user_facing_engine_error, user_facing_failure_message, ErrorLayer, MpvEventClass,
    PlaybackErrorKind, UnavailableCause,
};
pub use factory::{
    load_default_or_unavailable, load_from_or_unavailable, or_unavailable, EngineFactoryOutcome,
};
pub use gate::set_subtitle_fonts;
pub use gate::{
    gate_subtitle, mpv_options, sanitize_header_map, sanitize_proxy_headers, GateError,
    GatedStream, GatedSubtitle, SanitizedHeaders, UnsupportedKind, ALLOWED_PROXY_HEADERS,
    MAX_DROPPED_HEADER_NAMES, MAX_GATED_SUBTITLES, MAX_HEADER_VALUE_LEN, MPV_HARDENING_OPTIONS,
    MPV_WINDOWS_WID_OPTIONS,
};
pub use geometry::{physical_rect, wid_value};
#[cfg(feature = "libmpv")]
pub use libmpv::{default_library_filename, LibMpvEngine};
pub use player_thread::{
    EngineSnapshot, PlayerThreadConfig, ShutdownOutcome, ThreadedEngine, DEFAULT_COMMAND_CAPACITY,
    DEFAULT_EVENT_CAPACITY, DEFAULT_SNAPSHOT_CAPACITY,
};
pub use recovery::{ObservedState, RecoveryAction, RecoveryPolicy, WatchdogConfig};
pub use resume::{
    periodic_save_due, resume_decision, PlaybackContinuity, ResumeDecision, StreamFallback,
    MAX_FALLBACK_ATTEMPTS,
};
pub use state::{
    finished_threshold_secs, is_finished, EpisodeQueue, NoopProgressSink, PersistReason,
    PlaybackControls, Player, PlayerError, PlayerSnapshot, PlayerState, ProgressSink,
    ProgressUpdate, QueueItem, Seekability, MAX_EVENTS_PER_POLL, MAX_SPEED, MAX_VOLUME, MIN_SPEED,
    MIN_VOLUME, PROGRESS_PERSIST_INTERVAL_SECS,
};
pub use sync::{
    AudioDelay, SubSpeedPreset, SubtitleSync, MAX_AUDIO_DELAY_MS, MAX_SUB_DELAY_SECS,
    MAX_SUB_SPEED, MIN_SUB_SPEED,
};
pub use tracks::{
    codec_label, normalize_lang, parse_track_list, resolve_preferences, sanitize_track_list,
    subtitle_sync_identity, subtitle_track_key, subtitle_track_keys, ParsedTrackList,
    SelectionPlan, SubtitlePreference, TrackInfo, TrackKind, TrackNode, TrackPreferences,
    TrackSelection, MAX_TRACKS,
};
