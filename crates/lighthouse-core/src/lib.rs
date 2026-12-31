//! Domain types for Lighthouse.
//!
//! This crate is intentionally free of I/O: no filesystem, network, or
//! database access. It only defines the vocabulary shared by the metadata,
//! addon/extension, persistence, and UI layers, plus small validation
//! helpers. Everything here is an original, clean-room design.
//!
//! # Playback policy
//!
//! Only authorized sources are playable: direct HTTP(S) stream URLs and
//! external (browser / provider-app) URLs. Torrent-style identifiers such
//! as `infoHash` are deliberately **not** playable. That classification
//! lives where the protocol types live — `lighthouse-addon`'s
//! `classify_stream` / `StreamClass::Unsupported` — so this crate carries
//! no stream-classification vocabulary of its own; it does carry the
//! persisted playback-preference, progress, failure-attribution, and
//! candidate-ranking facts shared across layers. (An earlier `StreamSource` /
//! `SubtitleTrack` pair here was deleted 2026-12-28: nothing outside this
//! crate referenced it, and a second, divergent classification type is
//! exactly how policy leaks.)

mod collections;
mod distribution;
mod media;
mod onboarding;
mod palette;
mod playback;
mod prefs;
mod profile;
mod recovery_session;
mod smart;
mod statistics;

pub use collections::{
    collection_name_key, compose_smart_rules, ensure_name_available,
    normalize_collection_description, normalize_collection_name, plan_import,
    validate_smart_rules_strict, CollectionDef, CollectionError, CollectionResult,
    CollectionsExport, ImportConflictPolicy, ImportPlan, COLLECTIONS_EXPORT_FORMAT,
    COLLECTIONS_EXPORT_VERSION, MAX_COLLECTION_DESCRIPTION_CHARS, MAX_COLLECTION_ITEMS,
    MAX_COLLECTION_NAME_CHARS, MAX_EXPORT_COLLECTIONS, MAX_EXPORT_ITEMS,
};
pub use distribution::{
    classify_windows_write_target, evaluate_update, resolve_data_dir, update_check_due, AppVersion,
    DataDirInputs, DataDirResolution, DataDirSource, InstallMode, UpdateApplyPolicy, UpdateChannel,
    UpdateDecision, UpdateOffer, VersionParseError, WriteTargetClass, DATA_DIR_ENV_VAR,
    MAX_VERSION_CHARS, PACKAGE_ID, PORTABLE_DATA_DIR_NAME, PORTABLE_MARKER_FILE,
    UPDATE_CHECK_INTERVAL_SECS,
};
pub use media::{
    episode_key, normalize_title_for_search, parse_runtime_secs, Episode, MediaId, MediaIdentity,
    MediaItem, MediaKind, Season, MAX_DESCRIPTION_CHARS, MAX_EPISODE_NUMBER,
    MAX_EPISODE_RUNTIME_SECS, MAX_EXTERNAL_ID_CHARS, MAX_GENRES, MAX_GENRE_CHARS,
    MAX_PROVIDER_CHARS, MAX_SEASON_NUMBER, MAX_TITLE_CHARS, MAX_URL_CHARS,
};
pub use onboarding::{
    decide_onboarding, empty_state_for, first_addon_guidance, CompletionKind, EmptyState,
    EmptyStateAction, EmptyStateCause, EmptyStateContext, EmptyStateSection, FirstAddonGuidance,
    FirstAddonState, GuidanceStep, JourneyState, OnboardingDecision, OnboardingRecord,
    OnboardingResult, OnboardingStep, OnboardingTransitionError, SetupFacts, FIRST_ADDON_CAUTION,
    ONBOARDING_SETTINGS_KEY, ONBOARDING_VERSION,
};
pub use palette::{
    artwork_content_hash, extract_palette, fallback_palette, palette_or_fallback, ArtworkPalette,
    PaletteCache, PaletteError, PaletteKey, PaletteSource, PixelBuffer, PixelFormat, Srgb,
    AA_CONTRAST, DEFAULT_PALETTE_CACHE_CAPACITY, MAX_ARTWORK_DIMENSION, MAX_ARTWORK_ID_BYTES,
    MAX_ARTWORK_PIXELS, MAX_PALETTE_CACHE_CAPACITY, MAX_PALETTE_SAMPLES, ROOM_LUMINANCE_CAP,
    SHEET_MIN_ALPHA_PERMILLE,
};
pub use playback::{
    canonical_language_tag, finished_threshold_secs, is_finished, rank_candidates,
    recommended_pick, CandidateFacts, FactConfidence, LanguageMatch, LanguageTag, PickReason,
    PlaybackFailureLayer, ProgressState, QualityCap, RankedCandidate, RecoveryAction,
    SourceFingerprint, SourcedValue, SubtitleFpsPreset, SubtitlePreference, SubtitleSyncScope,
    SubtitleTiming, SubtitleTrackIdentity, SyncOffset, TrackLanguagePreferences, WatchProgress,
    FINISHED_REMAINING_FRACTION, FINISHED_THRESHOLD_MAX_SECS, FINISHED_THRESHOLD_MIN_FRACTION,
    FINISHED_THRESHOLD_MIN_SECS, IDENTITY_SUBTITLE_RATE_MICRO, MAX_SUBTITLE_RATE_MICRO,
    MAX_SUBTITLE_TRACK_KEY_CHARS, MAX_SYNC_OFFSET_MS, MIN_RESUME_POSITION_SECS,
    MIN_SUBTITLE_RATE_MICRO,
};
pub use prefs::{
    AppearancePreferences, CacheLimitMb, ErasureIntent, ErasureTarget, HardwareDecoding,
    LanguagePreferences, LegacyPreferences, MigrationOutcome, PerformancePreferences,
    PlaybackPreferences, PlaybackSpeed, Preferences, PreferencesLoad, PreferencesSavePlan,
    PrivacyPreferences, QuarantinedPreferences, ThemePreference, UiScalePercent, VolumePercent,
    PREFERENCES_QUARANTINE_SETTINGS_KEY, PREFERENCES_SETTINGS_KEY, PREFERENCES_VERSION,
};
pub use profile::{Collection, Profile, MAX_PROFILE_NAME_CHARS};
pub use recovery_session::{
    decide_restore, detect_previous_shutdown, FreshStartReason, PreviousShutdown, RestoreDecision,
    RestorePlan, SessionSection, SessionSnapshot, SessionTitle, ShutdownState, MAX_CLOCK_SKEW_SECS,
    MAX_EPISODE_KEY_CHARS, MAX_RECOVERY_AGE_SECS, MAX_SESSION_ID_CHARS, MAX_SESSION_TITLE_CHARS,
    RECOVERY_SESSION_SETTINGS_KEY, RECOVERY_SESSION_VERSION,
};
pub use smart::{
    evaluate_smart_rules, MatchMode, SmartCandidate, SmartCollectionRules, SmartRule,
    SMART_RULES_MAX, SMART_RULES_VERSION,
};
pub use statistics::{
    aggregate_statistics, DayActivity, GenreCount, SeriesEpisodeCount, Statistics,
    StatisticsRecord, StatisticsRecordSource, SECONDS_PER_DAY, SECONDS_PER_WEEK,
    STATISTICS_TOP_LIMIT,
};

use thiserror::Error;

/// Errors returned by the validation helpers in this crate.
///
/// `Display`/`Debug` never echo the rejected value: a URL field can
/// carry a token (addon config in a path segment, credentials in
/// userinfo), and these strings reach banners and logs. The field
/// name is the attribution; the value stays with the caller.
#[derive(Error, PartialEq)]
pub enum ValidationError {
    /// A required text field was empty (or only whitespace).
    #[error("{field} must not be empty")]
    EmptyField {
        /// Name of the offending field.
        field: &'static str,
    },
    /// A media identifier could not be parsed or contained bad characters.
    #[error("invalid media id")]
    InvalidMediaId(String),
    /// A URL field was not an absolute `http://` / `https://` URL.
    #[error("{field} must be an http(s) URL")]
    InvalidUrl {
        /// Name of the offending field.
        field: &'static str,
        /// The rejected value. Never rendered (may carry a token);
        /// kept for the caller's own handling only.
        value: String,
    },
    /// A numeric field fell outside its accepted range.
    #[error("{field} is out of range: {value}")]
    OutOfRange {
        /// Name of the offending field.
        field: &'static str,
        /// Human-readable rendering of the rejected value.
        value: String,
    },
}

impl std::fmt::Debug for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Redacting Debug: rejected values may carry tokens/hosts.
        match self {
            Self::EmptyField { field } => {
                f.debug_struct("EmptyField").field("field", field).finish()
            }
            Self::InvalidMediaId(_) => f.write_str("InvalidMediaId(<redacted>)"),
            Self::InvalidUrl { field, .. } => f
                .debug_struct("InvalidUrl")
                .field("field", field)
                .field("value", &"<redacted>")
                .finish(),
            Self::OutOfRange { field, .. } => f
                .debug_struct("OutOfRange")
                .field("field", field)
                .field("value", &"<redacted>")
                .finish(),
        }
    }
}

impl ValidationError {
    /// The plain-language user error for this validation failure.
    pub fn user_error(&self) -> UserError {
        UserError::new(UserErrorKind::InvalidInput)
    }
}

// --- User-facing error taxonomy ----------------------------------
//
// The one vocabulary the UI maps failures through (challenge-errors
// P1-1/P1-2/P2-4): every failure kind carries a plain-language
// `user_message`, the responsible `layer`, and whether retrying the
// same action can plausibly help (`retryable`, so the UI offers
// Retry only where it can work and "another stream" where it
// cannot). Messages are static strings: no raw host, URL, token,
// internal `[tag]`, or producer diagnostic can leak through them,
// because classification discards the input text entirely. Raw
// diagnostics belong in logs, never in these messages.

/// Which layer is responsible for a failure, for honest
/// attribution ("the stream host refused", not "check your
/// internet" for an expired link).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorLayer {
    /// The playback engine itself (missing/incompatible/not built).
    Engine,
    /// The stream/addon host refused, is dead, rate-limited,
    /// erroring, or presented an untrusted certificate.
    Host,
    /// The user's connection dropped, stalled, or cannot resolve.
    Network,
    /// The stream's bytes/format cannot be played here.
    Stream,
    /// An addon failed to answer usefully.
    Addon,
    /// Local saved data could not be read or written.
    Storage,
    /// What the user (or a config field) supplied is invalid.
    Input,
    /// Honestly unattributed; never guess a layer to blame.
    Unknown,
}

impl ErrorLayer {
    /// Plain-language name for UI attribution. Never carries a
    /// URL or producer-supplied string.
    pub fn label(self) -> &'static str {
        match self {
            Self::Engine => "the playback engine",
            Self::Host => "the stream host",
            Self::Network => "your connection",
            Self::Stream => "the stream",
            Self::Addon => "the addon",
            Self::Storage => "saved data",
            Self::Input => "the input",
            Self::Unknown => "an unknown cause",
        }
    }
}

/// Coarse, stable user-facing failure class. Producers classify
/// into this (directly, via [`UserError::from_http_status`], or via
/// [`UserError::classify_message`] for free-form engine strings);
/// the UI renders only [`UserErrorKind::user_message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UserErrorKind {
    /// Playback engine missing/incompatible/not in this build.
    EngineUnavailable,
    /// Host refused the link or it is dead/expired
    /// (HTTP 401/403/404/410/416). Same link will never work.
    HostRejected,
    /// The host's TLS certificate is expired/invalid/untrusted.
    /// Same stream fails identically (or the device clock is off).
    CertificateInvalid,
    /// Host asked us to slow down (HTTP 429). Waiting helps.
    RateLimited,
    /// Host-side transient error (HTTP 5xx).
    ServerError,
    /// Connection lost/unreachable/unresolvable.
    Network,
    /// Playback stalled/froze/never started and gave up.
    StallTimeout,
    /// A playback action (pause/seek/track/…) was not accepted.
    /// Not a stream problem; picking another stream is nonsense.
    CommandRejected,
    /// Bytes arrived but could not be decoded.
    Decode,
    /// Format cannot be played here.
    UnsupportedFormat,
    /// An addon failed to answer usefully.
    AddonFailed,
    /// Local saved data could not be read or written.
    StorageFailed,
    /// Supplied input/config is invalid.
    InvalidInput,
    /// Unclassified failure.
    Unknown,
}

impl UserErrorKind {
    /// The layer responsible for this kind of failure.
    pub fn layer(self) -> ErrorLayer {
        match self {
            Self::EngineUnavailable | Self::CommandRejected => ErrorLayer::Engine,
            Self::HostRejected
            | Self::CertificateInvalid
            | Self::RateLimited
            | Self::ServerError => ErrorLayer::Host,
            Self::Network | Self::StallTimeout => ErrorLayer::Network,
            Self::Decode | Self::UnsupportedFormat => ErrorLayer::Stream,
            Self::AddonFailed => ErrorLayer::Addon,
            Self::StorageFailed => ErrorLayer::Storage,
            Self::InvalidInput => ErrorLayer::Input,
            Self::Unknown => ErrorLayer::Unknown,
        }
    }

    /// Whether retrying the *same* action/stream could plausibly
    /// succeed without the user changing anything. `false` means
    /// the UI should lead with a different action (another stream,
    /// fix the input, reinstall), not Retry.
    pub fn retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::ServerError | Self::Network | Self::StallTimeout
        )
    }

    /// Plain-language message for the UI: no jargon, no URL/host/
    /// token, no internal tag, and it says what to do next.
    pub fn user_message(self) -> &'static str {
        match self {
            Self::EngineUnavailable => {
                "The playback engine is unavailable in this install. \
                 Reinstalling Lighthouse should restore it. Browsing still works."
            }
            Self::HostRejected => {
                "That stream link was refused or has expired. \
                 Pick another stream for this title."
            }
            Self::CertificateInvalid => {
                "That stream's security certificate is expired or invalid, so it \
                 cannot be trusted. Pick another stream for this title. If every \
                 stream fails this way, check your device's date and time."
            }
            Self::RateLimited => {
                "The stream host is asking us to slow down. Wait a moment, then try again."
            }
            Self::ServerError => {
                "The stream host ran into a problem. Wait a moment, then try again, \
                 or pick another stream."
            }
            Self::Network => "The connection was lost. Check your internet, then try again.",
            Self::StallTimeout => {
                "Playback stalled and could not recover. Try again, or pick another stream."
            }
            Self::CommandRejected => "That playback action was not accepted.",
            Self::Decode => {
                "This stream could not be played. Try a different stream for this title."
            }
            Self::UnsupportedFormat => {
                "This stream uses a format that cannot be played here. \
                 Try a different stream for this title."
            }
            Self::AddonFailed => {
                "An addon could not answer. Check it in Extensions, or pick another stream."
            }
            Self::StorageFailed => {
                "Your saved data could not be read or written. \
                 Your library may be intact; restarting the app may help."
            }
            Self::InvalidInput => "Please check what you entered and try again.",
            Self::Unknown => "Something went wrong. Try again, or pick another stream.",
        }
    }
}

/// A classified, user-safe error: a [`UserErrorKind`] and nothing
/// else. It deliberately carries no producer string, so `Display`
/// and `Debug` cannot leak a host, URL, or token. Keep the raw
/// diagnostic in logs alongside it, never inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UserError {
    kind: UserErrorKind,
}

impl UserError {
    pub fn new(kind: UserErrorKind) -> Self {
        Self { kind }
    }

    pub fn kind(self) -> UserErrorKind {
        self.kind
    }

    pub fn layer(self) -> ErrorLayer {
        self.kind.layer()
    }

    pub fn retryable(self) -> bool {
        self.kind.retryable()
    }

    pub fn user_message(self) -> &'static str {
        self.kind.user_message()
    }

    /// Classify an HTTP status. `None` for statuses that are not
    /// a user-facing failure here (2xx/3xx, and 400-class client
    /// errors other than the host-refusal set, which the caller
    /// must interpret in context).
    pub fn from_http_status(status: u16) -> Option<Self> {
        let kind = match status {
            401 | 403 | 404 | 410 | 416 => UserErrorKind::HostRejected,
            408 => UserErrorKind::Network,
            429 => UserErrorKind::RateLimited,
            500..=599 => UserErrorKind::ServerError,
            _ => return None,
        };
        Some(Self::new(kind))
    }

    /// Classify a free-form producer message (engine/addon/service
    /// strings). The input is used as evidence only and then
    /// discarded; nothing from it reaches the user. Precedence is
    /// most-specific-evidence first, so a dead link or an
    /// undecodable stream is never blamed on the user's
    /// connection, and bare digit substrings (ports, byte counts,
    /// ids) are not a status.
    pub fn classify_message(message: &str) -> Self {
        let lower = message.to_ascii_lowercase();
        let kind = if has_status(&lower, HOST_STATUSES) {
            UserErrorKind::HostRejected
        } else if has_certificate_failure(&lower) {
            UserErrorKind::CertificateInvalid
        } else if has_status(&lower, &[("429", &["too many requests"])])
            || lower.contains("too many requests")
            || lower.contains("rate limit")
        {
            UserErrorKind::RateLimited
        } else if has_status(&lower, SERVER_STATUSES) {
            UserErrorKind::ServerError
        } else if has_engine_unavailable(&lower) {
            UserErrorKind::EngineUnavailable
        } else if has_command_rejection(&lower) {
            UserErrorKind::CommandRejected
        } else if has_stall_timeout(&lower) {
            UserErrorKind::StallTimeout
        } else if lower.contains("unsupported") {
            UserErrorKind::UnsupportedFormat
        } else if ["decode", "codec", "demux", "invalid data", "corrupt"]
            .iter()
            .any(|k| lower.contains(k))
        {
            UserErrorKind::Decode
        } else if [
            "database",
            "sqlite",
            "saved data",
            "disk full",
            "no space left",
            "storage is full",
        ]
        .iter()
        .any(|k| lower.contains(k))
        {
            UserErrorKind::StorageFailed
        } else if lower.contains("invalid url")
            || lower.contains("invalid input")
            || lower.contains("must not be empty")
        {
            UserErrorKind::InvalidInput
        } else if [
            "network",
            "connection",
            "timed out",
            "timeout",
            "tls",
            "ssl",
            "http error",
            "dns",
            "resolve",
            "unreachable",
            "reset by peer",
        ]
        .iter()
        .any(|k| lower.contains(k))
        {
            UserErrorKind::Network
        } else if lower.contains("addon")
            && ["failed", "unavailable", "invalid response", "no response"]
                .iter()
                .any(|k| lower.contains(k))
        {
            UserErrorKind::AddonFailed
        } else {
            UserErrorKind::Unknown
        };
        Self::new(kind)
    }
}

impl std::fmt::Display for UserError {
    /// The safe user message — never a producer diagnostic.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.user_message())
    }
}

impl std::error::Error for UserError {}

const HOST_STATUSES: &[(&str, &[&str])] = &[
    ("401", &["unauthorized"]),
    ("403", &["forbidden"]),
    ("404", &["not found"]),
    ("410", &["gone"]),
    ("416", &["range not satisfiable", "requested range"]),
];

const SERVER_STATUSES: &[(&str, &[&str])] = &[
    ("500", &["internal server error"]),
    ("502", &["bad gateway"]),
    ("503", &["service unavailable"]),
    ("504", &["gateway timeout"]),
];

/// Whether `lower` reports one of `codes` *as an HTTP status*:
/// digits stand alone (not part of a port/byte count/id) and carry
/// status context — `http`/`status` just before, or the reason
/// phrase just after.
fn has_status(lower: &str, codes: &[(&str, &[&str])]) -> bool {
    codes.iter().any(|(code, reasons)| {
        lower.match_indices(code).any(|(start, _)| {
            let end = start + code.len();
            let standalone = !lower[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric())
                && !lower[end..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric());
            if !standalone {
                return false;
            }
            let http_context = lower[..start]
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|w| !w.is_empty())
                .rev()
                .take(3)
                .any(|w| matches!(w, "http" | "status"));
            let after = lower[end..].trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
            http_context || reasons.iter().any(|reason| after.starts_with(reason))
        })
    })
}

/// Expired/invalid/untrusted certificate evidence; a bare TLS
/// handshake failure stays `Network`.
fn has_certificate_failure(lower: &str) -> bool {
    const PROBLEMS: &[&str] = &[
        "expired",
        "invalid",
        "verify",
        "verification",
        "untrusted",
        "not trusted",
        "self-signed",
        "self signed",
        "mismatch",
        "revoked",
        "not yet valid",
        "unknown issuer",
        "certificate problem",
    ];
    lower.contains("hostname mismatch")
        || lower.contains("certificate") && PROBLEMS.iter().any(|p| lower.contains(p))
}

fn has_engine_unavailable(lower: &str) -> bool {
    // Internal `[tag]` prefixes are consumed here, never shown.
    const TAGS: &[&str] = &[
        "[dll-missing]",
        "[dll-unloadable]",
        "[dll-symbols]",
        "[dll-api]",
        "[engine-init]",
        "[engine-not-built]",
        "[engine-unavailable]",
    ];
    TAGS.iter().any(|tag| lower.contains(tag))
        || lower.contains("libmpv")
        || lower.contains("playback engine is unavailable")
        || lower.contains("engine unavailable")
        || lower.contains("not built into this build")
        || lower.contains("not included in this build")
}

/// Explicit command-rejection phrasing; a bare `rejected` (a host
/// rejecting a connection) is not evidence an action was refused.
fn has_command_rejection(lower: &str) -> bool {
    const PHRASES: &[&str] = &[
        "not supported by this engine",
        "property unavailable",
        "error accessing property",
        "invalid property",
        "invalid option",
        "invalid command",
        "command rejected",
    ];
    if PHRASES.iter().any(|phrase| lower.contains(phrase)) {
        return true;
    }
    has_word(lower, "rejected")
        && [
            "pause", "resume", "seek", "command", "property", "track", "volume", "mute",
            "subtitle", "audio",
        ]
        .iter()
        .any(|noun| has_word(lower, noun))
}

fn has_stall_timeout(lower: &str) -> bool {
    const PHRASES: &[&str] = &[
        "stall timeout",
        "picture froze",
        "froze and could not recover",
        "did not start loading",
        "watchdog gave up",
    ];
    has_word(lower, "stalled") || PHRASES.iter().any(|phrase| lower.contains(phrase))
}

/// Whole-token match, so `stalled` does not match in `installed`.
fn has_word(lower: &str, word: &str) -> bool {
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| token == word)
}

/// Convenience alias for validation results.
pub type ValidationResult<T> = Result<T, ValidationError>;

/// Returns `true` if `value` looks like an absolute HTTP(S) URL with a host.
///
/// This is a deliberately small check (the core crate takes no URL-parsing
/// dependency); full parsing and the egress gate (private/loopback
/// hosts, redirects) happen at the network layer before any fetch.
/// It is still the storage backstop for addon-supplied artwork, so
/// it refuses the shapes the metadata mapping layer already drops
/// (Team 11 meta audit): credentialed URLs (userinfo — the fetch
/// gate refuses them, so storing one only persists credentials at
/// rest in a dead URL), whitespace anywhere (not just the host),
/// and backslashes (special-scheme URL parsers treat `\` as `/`,
/// so `https://example.org\@evil.example/` does not mean what it
/// appears to mean).
pub(crate) fn is_http_url(value: &str) -> bool {
    let rest = match value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
    {
        Some(rest) => rest,
        None => return false,
    };
    if value.chars().any(|c| c.is_whitespace() || c == '\\') {
        return false;
    }
    // Authority (up to the first path/query/fragment delimiter)
    // must be non-empty and carry no userinfo.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !authority.is_empty() && !authority.contains('@')
}

pub(crate) fn require_non_empty(field: &'static str, value: &str) -> ValidationResult<()> {
    if value.trim().is_empty() {
        Err(ValidationError::EmptyField { field })
    } else {
        Ok(())
    }
}

pub(crate) fn require_http_url(field: &'static str, value: &str) -> ValidationResult<()> {
    if is_http_url(value) {
        Ok(())
    } else {
        Err(ValidationError::InvalidUrl {
            field,
            value: value.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{is_http_url, ErrorLayer, UserError, UserErrorKind, ValidationError};

    #[test]
    fn http_url_check() {
        assert!(is_http_url("https://example.com/poster.jpg"));
        assert!(is_http_url("http://cdn.example.com:8080/a?b=c"));
        assert!(!is_http_url("ftp://example.com/file"));
        assert!(!is_http_url("magnet:?xt=urn:btih:abc"));
        assert!(!is_http_url("https://"));
        assert!(!is_http_url("/relative/path.jpg"));
        assert!(!is_http_url("example.com/no-scheme"));
        // Team 11: credentialed artwork, whitespace anywhere, and
        // backslash authority confusion are refused at the core
        // backstop, matching the metadata mapping layer.
        assert!(!is_http_url("https://user:pass@example.com/p.jpg"));
        assert!(!is_http_url("https://example.com/a b.jpg"));
        assert!(!is_http_url("https://example.com\\@evil.example/p.jpg"));
        // An `@` in the path/query is not userinfo.
        assert!(is_http_url("https://example.com/@user/p.jpg"));
    }

    #[test]
    fn user_error_taxonomy_layer_retryable_and_plain_message() {
        // (kind, layer, retryable, message needle)
        let cases = [
            (
                UserErrorKind::EngineUnavailable,
                ErrorLayer::Engine,
                false,
                "playback engine",
            ),
            (
                UserErrorKind::HostRejected,
                ErrorLayer::Host,
                false,
                "another stream",
            ),
            (
                UserErrorKind::CertificateInvalid,
                ErrorLayer::Host,
                false,
                "certificate",
            ),
            (UserErrorKind::RateLimited, ErrorLayer::Host, true, "wait"),
            (
                UserErrorKind::ServerError,
                ErrorLayer::Host,
                true,
                "try again",
            ),
            (
                UserErrorKind::Network,
                ErrorLayer::Network,
                true,
                "connection",
            ),
            (
                UserErrorKind::StallTimeout,
                ErrorLayer::Network,
                true,
                "stalled",
            ),
            (
                UserErrorKind::CommandRejected,
                ErrorLayer::Engine,
                false,
                "action",
            ),
            (
                UserErrorKind::Decode,
                ErrorLayer::Stream,
                false,
                "different stream",
            ),
            (
                UserErrorKind::UnsupportedFormat,
                ErrorLayer::Stream,
                false,
                "different stream",
            ),
            (
                UserErrorKind::AddonFailed,
                ErrorLayer::Addon,
                false,
                "addon",
            ),
            (
                UserErrorKind::StorageFailed,
                ErrorLayer::Storage,
                false,
                "saved data",
            ),
            (
                UserErrorKind::InvalidInput,
                ErrorLayer::Input,
                false,
                "check",
            ),
            (
                UserErrorKind::Unknown,
                ErrorLayer::Unknown,
                false,
                "try again",
            ),
        ];
        for (kind, layer, retryable, needle) in cases {
            let err = UserError::new(kind);
            assert_eq!(err.kind(), kind);
            assert_eq!(err.layer(), layer, "{kind:?}");
            assert_eq!(kind.layer(), layer, "{kind:?}");
            assert_eq!(err.retryable(), retryable, "{kind:?}");
            assert_eq!(kind.retryable(), retryable, "{kind:?}");
            let msg = err.user_message();
            assert_eq!(msg, kind.user_message());
            assert!(msg.to_ascii_lowercase().contains(needle), "{kind:?}: {msg}");
            // Plain copy: no internal tags, jargon, or raw diagnostics.
            for banned in [
                "[", "]", "http", "://", "dll", "egress", "schema", "io error",
            ] {
                assert!(
                    !msg.to_ascii_lowercase().contains(banned),
                    "{kind:?}: {msg}"
                );
            }
            // Display is the safe user message, never a diagnostic.
            assert_eq!(err.to_string(), msg);
        }
        // Host/cert failures must not blame the user's connection.
        for kind in [
            UserErrorKind::HostRejected,
            UserErrorKind::CertificateInvalid,
        ] {
            assert!(!kind.user_message().contains("internet"), "{kind:?}");
        }
        // A rejected command is not a stream problem.
        assert!(!UserErrorKind::CommandRejected
            .user_message()
            .contains("stream"));
    }

    #[test]
    fn classify_message_maps_real_failures_without_leaking_input() {
        let secret = "s3cr3t-token-value";
        let cases: &[(&str, UserErrorKind)] = &[
            ("HTTP error 403 Forbidden", UserErrorKind::HostRejected),
            ("HTTP/1.1 404 Not Found", UserErrorKind::HostRejected),
            ("410 Gone", UserErrorKind::HostRejected),
            (
                "HTTP error 416 Range Not Satisfiable",
                UserErrorKind::HostRejected,
            ),
            (
                "TLS handshake failed: certificate expired",
                UserErrorKind::CertificateInvalid,
            ),
            (
                "SSL certificate problem: self-signed certificate",
                UserErrorKind::CertificateInvalid,
            ),
            (
                "HTTP error 429 Too Many Requests",
                UserErrorKind::RateLimited,
            ),
            (
                "HTTP error 503 Service Unavailable",
                UserErrorKind::ServerError,
            ),
            ("connection reset by peer", UserErrorKind::Network),
            ("DNS resolution failed", UserErrorKind::Network),
            (
                "Playback stalled and could not recover",
                UserErrorKind::StallTimeout,
            ),
            ("stall timeout", UserErrorKind::StallTimeout),
            ("pause rejected", UserErrorKind::CommandRejected),
            (
                "audio track selection is not supported by this engine",
                UserErrorKind::CommandRejected,
            ),
            ("property unavailable", UserErrorKind::CommandRejected),
            ("failed to decode: connection reset", UserErrorKind::Decode),
            (
                "unsupported codec over network",
                UserErrorKind::UnsupportedFormat,
            ),
            (
                "[engine-not-built] compiled without libmpv",
                UserErrorKind::EngineUnavailable,
            ),
            ("libmpv-2.dll not found", UserErrorKind::EngineUnavailable),
            ("database is locked", UserErrorKind::StorageFailed),
            ("loading failed", UserErrorKind::Unknown),
            // Bare digits are not a status: port / byte count / id.
            ("error opening https://x:4030/v", UserErrorKind::Unknown),
            (
                "read 404123 bytes, then loading failed",
                UserErrorKind::Unknown,
            ),
        ];
        for (message, kind) in cases {
            let err = UserError::classify_message(message);
            assert_eq!(err.kind(), *kind, "{message}");
        }
        // Nothing from the raw input survives into message/Display/Debug.
        let raw = format!(
            "HTTP error 403 Forbidden opening https://cdn-{secret}.example.test/{secret}/v.mkv?token={secret} [engine-not-built]"
        );
        let err = UserError::classify_message(&raw);
        for rendered in [
            err.user_message().to_owned(),
            err.to_string(),
            format!("{err:?}"),
        ] {
            assert!(!rendered.contains(secret), "{rendered}");
            assert!(!rendered.contains("example.test"), "{rendered}");
            assert!(!rendered.contains("https://"), "{rendered}");
            assert!(!rendered.contains("[engine-not-built]"), "{rendered}");
        }
    }

    #[test]
    fn http_status_mapping_is_typed_not_stringly() {
        for status in [401, 403, 404, 410, 416] {
            let err = UserError::from_http_status(status).unwrap();
            assert_eq!(err.kind(), UserErrorKind::HostRejected, "{status}");
            assert!(!err.retryable(), "{status}");
        }
        assert_eq!(
            UserError::from_http_status(429).unwrap().kind(),
            UserErrorKind::RateLimited
        );
        assert!(UserError::from_http_status(429).unwrap().retryable());
        for status in [500, 502, 503, 504] {
            let err = UserError::from_http_status(status).unwrap();
            assert_eq!(err.kind(), UserErrorKind::ServerError, "{status}");
            assert!(err.retryable(), "{status}");
        }
        assert_eq!(
            UserError::from_http_status(408).unwrap().kind(),
            UserErrorKind::Network
        );
        for status in [200, 204, 301, 400] {
            assert!(UserError::from_http_status(status).is_none(), "{status}");
        }
    }

    #[test]
    fn validation_errors_map_to_plain_input_errors_without_echoing_value() {
        let secret = "https://user:s3cr3t-token-value@host.example.test/manifest.json";
        let err = ValidationError::InvalidUrl {
            field: "poster",
            value: secret.to_owned(),
        };
        let user = err.user_error();
        assert_eq!(user.kind(), UserErrorKind::InvalidInput);
        assert_eq!(user.layer(), ErrorLayer::Input);
        assert!(!user.retryable());
        // Neither the typed error's Display/Debug nor the user
        // message may echo the rejected (possibly token-bearing) URL.
        for rendered in [
            err.to_string(),
            format!("{err:?}"),
            user.user_message().to_owned(),
        ] {
            assert!(!rendered.contains("s3cr3t-token-value"), "{rendered}");
            assert!(!rendered.contains("host.example.test"), "{rendered}");
        }
        assert!(err.to_string().contains("poster"));
    }
}
