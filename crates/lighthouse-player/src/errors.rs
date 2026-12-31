//! Playback error taxonomy and honest degradation (SPI-24, SPI-30).
//!
//! [`EngineError`] keeps its original two variants (back-compat for
//! exhaustive matches in the app); this module layers a stable
//! classification on top: every failure maps to a
//! [`PlaybackErrorKind`], a responsible [`ErrorLayer`], whether a
//! retry can plausibly help, and a plain-language user message.
//! Messages never contain a stream URL or header value.
//!
//! The user-facing taxonomy itself is `lighthouse_core`'s
//! ([`lighthouse_core::UserError`]): [`PlaybackErrorKind::user_error`]
//! is the mapping, and `layer`/`retryable`/`user_message` delegate
//! to it, so player and core can never drift into two vocabularies
//! for the same failure. The one deliberate refinement is
//! [`UnavailableCause`]: core has a single `EngineUnavailable`
//! message, while the player knows *why* the engine is unavailable
//! and keeps the cause-specific remedy (reinstall vs. restart vs.
//! not-in-this-build) instead of core's generic reinstall advice,
//! which would be wrong for e.g. `NotBuiltIn`/`InitFailed`.
//!
//! Strict mpv event classification also lives here as a pure
//! function so it is headless-testable without a DLL: only terminal
//! end-file errors stop playback; benign raw event errors are
//! logged-and-ignored, never fatal (the SPI-24 regression class).

use crate::engine::EngineError;

/// Why the engine itself is unavailable. Distinguishes "DLL absent"
/// (user/installer action) from "DLL present but wrong" (replace
/// the file) from "not built into this build" (nothing the user
/// can do) — three different honest messages, one old string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableCause {
    /// `libmpv-2.dll` (or platform equivalent) not beside the exe.
    LibraryMissing,
    /// Library present but could not be loaded (wrong arch,
    /// missing dependency, corrupt).
    LibraryUnloadable,
    /// Library loaded but lacks required client-API symbols.
    SymbolsMissing,
    /// Client API major version is not the one we target.
    ApiIncompatible,
    /// Instance creation / option / initialize failure.
    InitFailed,
    /// This build was compiled without the `libmpv` feature.
    NotBuiltIn,
    /// Caller supplied a free-form reason we cannot classify.
    Other,
}

impl UnavailableCause {
    /// Stable machine-readable tag embedded at the start of the
    /// reason string (`"[dll-missing] …"`) so classification
    /// survives the existing `EngineError::Unavailable(String)`
    /// shape without a breaking variant change.
    pub fn tag(self) -> &'static str {
        match self {
            Self::LibraryMissing => "dll-missing",
            Self::LibraryUnloadable => "dll-unloadable",
            Self::SymbolsMissing => "dll-symbols",
            Self::ApiIncompatible => "dll-api",
            Self::InitFailed => "engine-init",
            Self::NotBuiltIn => "engine-not-built",
            Self::Other => "engine-unavailable",
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        Some(match tag {
            "dll-missing" => Self::LibraryMissing,
            "dll-unloadable" => Self::LibraryUnloadable,
            "dll-symbols" => Self::SymbolsMissing,
            "dll-api" => Self::ApiIncompatible,
            "engine-init" => Self::InitFailed,
            "engine-not-built" => Self::NotBuiltIn,
            "engine-unavailable" => Self::Other,
            _ => return None,
        })
    }

    /// Reason string carrying the tag, for `EngineError::Unavailable`.
    pub fn reason(self, detail: &str) -> String {
        format!("[{}] {detail}", self.tag())
    }

    /// Cause-specific plain-language message. Static and
    /// leak-free; refines core's generic `EngineUnavailable`
    /// message with the remedy that actually applies.
    pub fn user_message(self) -> &'static str {
        match self {
            Self::LibraryMissing => {
                "The playback engine file (libmpv) is missing next to the app. \
                 Reinstalling Lighthouse should restore it. Browsing still works."
            }
            Self::LibraryUnloadable => {
                "The playback engine file (libmpv) could not be loaded — it may be \
                 damaged or for a different Windows version. Reinstalling should fix it."
            }
            Self::SymbolsMissing | Self::ApiIncompatible => {
                "The playback engine file (libmpv) is an incompatible version. \
                 Reinstalling Lighthouse should restore the matching one."
            }
            Self::InitFailed => "The playback engine could not start. Restarting the app may help.",
            Self::NotBuiltIn => "Playback is not included in this build yet. Browsing still works.",
            Self::Other => "Playback is unavailable right now. Browsing still works.",
        }
    }
}

/// Which layer is responsible — shown in diagnostics so a network
/// stall is never blamed on the decoder and vice versa.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorLayer {
    Engine,
    /// The stream's host refused the request, the link is dead
    /// (HTTP 403/404/410/416), or its TLS certificate cannot be
    /// trusted — not the user's connection.
    Host,
    Network,
    Stream,
    Display,
    Unknown,
}

impl From<ErrorLayer> for lighthouse_core::ErrorLayer {
    /// Shared layers map exactly. `Display` has no core
    /// counterpart, so it becomes honestly `Unknown` rather than
    /// being guessed into a layer core does not mean.
    fn from(layer: ErrorLayer) -> Self {
        match layer {
            ErrorLayer::Engine => Self::Engine,
            ErrorLayer::Host => Self::Host,
            ErrorLayer::Network => Self::Network,
            ErrorLayer::Stream => Self::Stream,
            ErrorLayer::Display | ErrorLayer::Unknown => Self::Unknown,
        }
    }
}

impl From<lighthouse_core::ErrorLayer> for ErrorLayer {
    /// Shared layers map exactly; core-only layers
    /// (`Addon`/`Storage`/`Input`, never produced by a playback
    /// failure) become `Unknown` in the player's vocabulary.
    fn from(layer: lighthouse_core::ErrorLayer) -> Self {
        match layer {
            lighthouse_core::ErrorLayer::Engine => Self::Engine,
            lighthouse_core::ErrorLayer::Host => Self::Host,
            lighthouse_core::ErrorLayer::Network => Self::Network,
            lighthouse_core::ErrorLayer::Stream => Self::Stream,
            lighthouse_core::ErrorLayer::Addon
            | lighthouse_core::ErrorLayer::Storage
            | lighthouse_core::ErrorLayer::Input
            | lighthouse_core::ErrorLayer::Unknown => Self::Unknown,
        }
    }
}

/// Coarse, stable playback failure class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackErrorKind {
    EngineUnavailable(UnavailableCause),
    /// Host refused the stream URL or it is dead/expired
    /// (HTTP 401/403/404/410/416). Retrying the same URL cannot
    /// help; another stream can.
    HostRejected,
    /// The host's TLS certificate is expired, invalid, or
    /// untrusted. Retrying the same stream fails identically;
    /// another stream can work (unless the device clock is wrong,
    /// which the user message names).
    CertificateInvalid,
    /// Host asked us to slow down (HTTP 429). Waiting helps;
    /// blaming the user's connection would be dishonest.
    RateLimited,
    /// Host-side transient error (HTTP 500/502/503/504).
    ServerError,
    /// Host unreachable / connection dropped / TLS handshake
    /// failure without certificate evidence / transient HTTP
    /// error (e.g. 5xx).
    Network,
    /// Bytes arrived but could not be decoded (codec/container).
    Decode,
    /// Format we classify as not playable (see `compat`).
    UnsupportedFormat,
    /// Watchdog gave up: stall / no frames / load never started.
    StallTimeout,
    /// Command rejected for a non-fatal reason.
    CommandRejected,
    Unknown,
}

impl PlaybackErrorKind {
    pub fn unavailable_cause(self) -> Option<UnavailableCause> {
        match self {
            Self::EngineUnavailable(cause) => Some(cause),
            _ => None,
        }
    }

    /// The core user-facing error for this playback failure.
    /// Carries only the classified kind — no producer string,
    /// stream URL, header, or internal `[tag]` can leak through
    /// it (see `lighthouse_core::UserError`).
    pub fn user_error(self) -> lighthouse_core::UserError {
        lighthouse_core::UserError::new(self.into())
    }

    /// Responsible layer, delegated to the core taxonomy (so a
    /// rejected command is the engine's, as core has it, not
    /// `Unknown`).
    pub fn layer(self) -> ErrorLayer {
        self.user_error().layer().into()
    }

    /// Whether retrying the same stream could plausibly succeed
    /// without the user changing anything. Delegated to core.
    pub fn retryable(self) -> bool {
        self.user_error().retryable()
    }

    /// Plain-language message for the UI. No jargon, no URLs, and
    /// it says what the user can do next where that is known.
    /// Delegated to core, except engine-unavailable causes keep
    /// their cause-specific remedy (see module docs).
    pub fn user_message(self) -> &'static str {
        match self {
            Self::EngineUnavailable(cause) => cause.user_message(),
            _ => self.user_error().user_message(),
        }
    }
}

impl From<PlaybackErrorKind> for lighthouse_core::UserErrorKind {
    fn from(kind: PlaybackErrorKind) -> Self {
        match kind {
            // The cause stays player-side detail; core's kind is
            // the single engine-unavailable class.
            PlaybackErrorKind::EngineUnavailable(_) => Self::EngineUnavailable,
            PlaybackErrorKind::HostRejected => Self::HostRejected,
            PlaybackErrorKind::CertificateInvalid => Self::CertificateInvalid,
            PlaybackErrorKind::RateLimited => Self::RateLimited,
            PlaybackErrorKind::ServerError => Self::ServerError,
            PlaybackErrorKind::Network => Self::Network,
            PlaybackErrorKind::Decode => Self::Decode,
            PlaybackErrorKind::UnsupportedFormat => Self::UnsupportedFormat,
            PlaybackErrorKind::StallTimeout => Self::StallTimeout,
            PlaybackErrorKind::CommandRejected => Self::CommandRejected,
            PlaybackErrorKind::Unknown => Self::Unknown,
        }
    }
}

impl From<PlaybackErrorKind> for lighthouse_core::UserError {
    fn from(kind: PlaybackErrorKind) -> Self {
        kind.user_error()
    }
}

/// Classify an [`EngineError`] into the taxonomy. Unavailable
/// reasons carrying a `[tag]` prefix (see [`UnavailableCause`])
/// classify exactly; untagged reasons fall back to keyword checks
/// so older call sites still degrade sensibly.
pub fn classify_engine_error(error: &EngineError) -> PlaybackErrorKind {
    match error {
        EngineError::Unavailable(reason) => {
            let cause = reason
                .strip_prefix('[')
                .and_then(|rest| rest.split_once(']'))
                .and_then(|(tag, _)| UnavailableCause::from_tag(tag))
                .unwrap_or_else(|| guess_unavailable_cause(reason));
            PlaybackErrorKind::EngineUnavailable(cause)
        }
        EngineError::CommandFailed(message) => classify_failure_message(message),
    }
}

/// The one clear, user-facing sentence for a terminal playback
/// failure message. Classified evidence keeps its honest blame
/// (an HTTP 403/404 is the host's dead link, never the user's
/// connection; 429/5xx are the host's, retryable); an
/// unclassifiable producer string ("loading failed", a raw
/// engine detail, anything carrying a URL/token/tag) is never
/// shown verbatim — it becomes the plain stream-failure
/// sentence. This is what the error plate and the fallback
/// orchestrator's `last_error` carry.
pub fn user_facing_failure_message(message: &str) -> &'static str {
    match classify_failure_message(message) {
        PlaybackErrorKind::Unknown => {
            "This stream could not be played. Try a different stream for this title."
        }
        kind => kind.user_message(),
    }
}

/// [`user_facing_failure_message`] for an [`EngineError`]:
/// engine-unavailable causes keep their cause-specific remedy
/// (and never leak the internal `[tag]` or producer detail).
pub fn user_facing_engine_error(error: &EngineError) -> &'static str {
    match classify_engine_error(error) {
        PlaybackErrorKind::Unknown => {
            "This stream could not be played. Try a different stream for this title."
        }
        kind => kind.user_message(),
    }
}

fn guess_unavailable_cause(reason: &str) -> UnavailableCause {
    let lower = reason.to_ascii_lowercase();
    // Missing symbols is more specific than a missing file:
    // "dll missing symbols …" is a present-but-wrong library.
    if lower.contains("symbol")
        && ["missing", "not found", "unresolved"]
            .iter()
            .any(|k| lower.contains(k))
    {
        UnavailableCause::SymbolsMissing
    } else if lower.contains("not found") || lower.contains("missing") && lower.contains("dll") {
        UnavailableCause::LibraryMissing
    } else if lower.contains("not built") || lower.contains("not included") {
        UnavailableCause::NotBuiltIn
    } else if lower.contains("incompatible") || has_version_mismatch_context(&lower) {
        UnavailableCause::ApiIncompatible
    } else {
        UnavailableCause::Other
    }
}

/// Bare `version` is not evidence of incompatibility ("version
/// check ok", "version 2.0 loaded" must not trigger a reinstall
/// message); require mismatch/wrong/unsupported/API context.
fn has_version_mismatch_context(lower: &str) -> bool {
    const PHRASES: &[&str] = &[
        "version mismatch",
        "mismatched version",
        "wrong version",
        "unsupported version",
        "version not supported",
        "version too old",
        "version too new",
        "api version",
        "major version",
    ];
    PHRASES.iter().any(|phrase| lower.contains(phrase))
}

/// Classify a free-form engine failure message (mpv error strings
/// are generic: "loading failed", "error opening …"). Keyword
/// based and conservative: unknown stays `Unknown`, never blamed
/// on the network without evidence.
///
/// Precedence is most-specific-evidence first (P1-2): an HTTP
/// host status (401/403/404/410/416 in status context) beats
/// everything, then certificate, rate-limit (429) and
/// server-error (5xx) statuses — mirroring core's taxonomy so
/// a throttled/erroring host is never blamed on the user's
/// connection — then command-rejection and stall
/// evidence, then unsupported/decode evidence beats generic
/// network words, so a mixed message never blames the user's
/// connection for a dead link or an undecodable stream.
///
/// `CommandRejected`/`StallTimeout` are produced only from
/// explicit phrasing (mirroring the real producers: engine
/// trait defaults, libmpv argument validation, recovery
/// watchdog give-up reasons). They cannot be inferred from
/// [`EngineError::CommandFailed`] alone — load failures share
/// that variant, so blanket-mapping it would misclassify e.g.
/// an HTTP 403 load as a rejected pause. A call site that knows
/// a non-load command was rejected should use
/// `PlaybackErrorKind::CommandRejected` directly; likewise the
/// watchdog owner knows a give-up is `StallTimeout` without
/// round-tripping its reason string through here.
pub fn classify_failure_message(message: &str) -> PlaybackErrorKind {
    let lower = message.to_ascii_lowercase();
    const NETWORK: &[&str] = &[
        "network",
        "connection",
        "timed out",
        "timeout",
        "tls",
        "ssl",
        // Remaining HTTP errors are transient; the host,
        // rate-limit, and server statuses are handled above.
        "http error",
        "dns",
        "resolve",
        "name or service not known",
        "temporary failure in name resolution",
        "unreachable",
        "reset by peer",
        "eof reached prematurely",
    ];
    const DECODE: &[&str] = &[
        "decode",
        "codec",
        "demux",
        "invalid data",
        "corrupt",
        "no video or audio",
    ];
    if has_status(&lower, HOST_STATUSES) {
        PlaybackErrorKind::HostRejected
    } else if has_certificate_failure(&lower) {
        PlaybackErrorKind::CertificateInvalid
    } else if has_status(&lower, &[("429", &["too many requests"])])
        || lower.contains("too many requests")
        || lower.contains("rate limit")
    {
        PlaybackErrorKind::RateLimited
    } else if has_status(&lower, SERVER_STATUSES) {
        PlaybackErrorKind::ServerError
    } else if has_command_rejection(&lower) {
        PlaybackErrorKind::CommandRejected
    } else if has_stall_timeout(&lower) {
        PlaybackErrorKind::StallTimeout
    } else if lower.contains("unsupported") {
        PlaybackErrorKind::UnsupportedFormat
    } else if DECODE.iter().any(|k| lower.contains(k)) {
        PlaybackErrorKind::Decode
    } else if NETWORK.iter().any(|k| lower.contains(k)) {
        PlaybackErrorKind::Network
    } else {
        PlaybackErrorKind::Unknown
    }
}

/// Whether `word` appears as a whole token, so e.g. `stalled`
/// does not match inside `installed`.
fn has_word(lower: &str, word: &str) -> bool {
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| token == word)
}

/// Expired/invalid/untrusted TLS certificate evidence. Requires
/// `certificate` plus a problem word, so a healthy certificate
/// mention or a bare TLS handshake failure stays `Network`.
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
        "unable to get local issuer",
        "certificate problem",
    ];
    lower.contains("hostname mismatch")
        || lower.contains("certificate") && PROBLEMS.iter().any(|p| lower.contains(p))
}

/// Explicit command-rejection phrasing from the real producers:
/// engine trait defaults ("… is not supported by this engine"),
/// libmpv argument validation ("invalid property/command/option
/// …"), mpv property errors, and `… rejected` with a command
/// noun. A bare `rejected` (e.g. a host rejecting a connection)
/// is not evidence a playback action was refused.
fn has_command_rejection(lower: &str) -> bool {
    const PHRASES: &[&str] = &[
        "not supported by this engine",
        "property unavailable",
        "error accessing property",
        "invalid property",
        "invalid option",
        "invalid command",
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

/// Watchdog give-up phrasing (recovery.rs reasons) and explicit
/// stall wording. A generic `timeout`/`timed out` stays
/// `Network`; only stall/freeze/no-start evidence lands here.
fn has_stall_timeout(lower: &str) -> bool {
    const PHRASES: &[&str] = &[
        "stall timeout",
        "picture froze",
        "froze and could not recover",
        "did not start loading",
        "could not start for this stream",
        "watchdog gave up",
    ];
    has_word(lower, "stalled") || PHRASES.iter().any(|phrase| lower.contains(phrase))
}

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
/// the digits must stand alone (not part of a port, byte count,
/// or id — `…:4030/…`, `404123 bytes`, `abc403xyz` are not
/// evidence) and carry status context, either `http`/`status`
/// just before (`HTTP error 403`, `HTTP/1.1 404`, `status code:
/// 404`) or the code's reason phrase just after (`403 Forbidden`,
/// `410 Gone`, `416 Range Not Satisfiable`).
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
            let before: Vec<&str> = lower[..start]
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|w| !w.is_empty())
                .collect();
            let http_context = before
                .iter()
                .rev()
                .take(3)
                .any(|w| matches!(*w, "http" | "status"));
            let after = lower[end..].trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
            http_context || reasons.iter().any(|reason| after.starts_with(reason))
        })
    })
}

// --- Strict mpv event classification (SPI-24) -------------------

/// mpv_event_id values we classify (client.h). Kept here, not only
/// in the feature-gated FFI module, so the classification table is
/// tested in the default build.
pub mod mpv_event {
    pub const NONE: i32 = 0;
    pub const SHUTDOWN: i32 = 1;
    pub const LOG_MESSAGE: i32 = 2;
    pub const START_FILE: i32 = 6;
    pub const END_FILE: i32 = 7;
    pub const FILE_LOADED: i32 = 8;
    pub const SEEK: i32 = 20;
    pub const PLAYBACK_RESTART: i32 = 21;
    pub const PROPERTY_CHANGE: i32 = 22;
}

/// mpv_end_file_reason values (client.h).
pub mod mpv_end_reason {
    pub const EOF: i32 = 0;
    pub const STOP: i32 = 2;
    pub const QUIT: i32 = 3;
    pub const ERROR: i32 = 4;
    pub const REDIRECT: i32 = 5;
}

/// What a raw mpv event means for playback. The load-bearing rule:
/// only `TerminalError` (end-file with reason=error) and `Shutdown`
/// may stop playback. A nonzero `error` field on any other event
/// is benign (SPI-24: treating it as fatal broke every stream).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpvEventClass {
    None,
    Shutdown,
    FileLoaded,
    PlaybackRestart,
    Seek,
    PropertyChange,
    Ended,
    TerminalError,
    /// Our own stop / redirect mpv handles internally / log noise /
    /// unknown future event ids. Never fatal.
    Benign,
}

pub fn classify_mpv_event(event_id: i32, end_reason: Option<i32>) -> MpvEventClass {
    match event_id {
        mpv_event::NONE => MpvEventClass::None,
        mpv_event::SHUTDOWN => MpvEventClass::Shutdown,
        mpv_event::FILE_LOADED => MpvEventClass::FileLoaded,
        mpv_event::PLAYBACK_RESTART => MpvEventClass::PlaybackRestart,
        mpv_event::SEEK => MpvEventClass::Seek,
        mpv_event::PROPERTY_CHANGE => MpvEventClass::PropertyChange,
        mpv_event::END_FILE => match end_reason {
            Some(mpv_end_reason::EOF) => MpvEventClass::Ended,
            Some(mpv_end_reason::ERROR) => MpvEventClass::TerminalError,
            // STOP/QUIT/REDIRECT/unknown: not a failure.
            _ => MpvEventClass::Benign,
        },
        _ => MpvEventClass::Benign,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dll_absent_taxonomy_is_distinct_and_plain() {
        for (cause, needle) in [
            (UnavailableCause::LibraryMissing, "missing"),
            (UnavailableCause::LibraryUnloadable, "could not be loaded"),
            (UnavailableCause::ApiIncompatible, "incompatible version"),
            (UnavailableCause::NotBuiltIn, "not included in this build"),
        ] {
            let err = EngineError::Unavailable(cause.reason("detail"));
            let kind = classify_engine_error(&err);
            assert_eq!(kind, PlaybackErrorKind::EngineUnavailable(cause));
            assert!(
                kind.user_message().contains(needle),
                "{}",
                kind.user_message()
            );
            assert!(!kind.retryable());
            assert_eq!(kind.layer(), ErrorLayer::Engine);
        }
        // Untagged legacy reason still classifies.
        let legacy = EngineError::Unavailable("libmpv-2.dll not found".to_owned());
        assert_eq!(
            classify_engine_error(&legacy),
            PlaybackErrorKind::EngineUnavailable(UnavailableCause::LibraryMissing)
        );
    }

    #[test]
    fn failure_messages_classify_conservatively() {
        assert_eq!(
            classify_failure_message("Connection reset by peer"),
            PlaybackErrorKind::Network
        );
        assert_eq!(
            classify_failure_message("HTTP error 503"),
            PlaybackErrorKind::ServerError
        );
        assert_eq!(
            classify_failure_message("failed to decode frame"),
            PlaybackErrorKind::Decode
        );
        assert_eq!(
            classify_failure_message("unsupported codec"),
            PlaybackErrorKind::UnsupportedFormat
        );
        // Generic mpv strings must not be blamed on the network.
        assert_eq!(
            classify_failure_message("loading failed"),
            PlaybackErrorKind::Unknown
        );
        assert!(PlaybackErrorKind::Network.retryable());
        assert!(!PlaybackErrorKind::Decode.retryable());
    }

    #[test]
    fn http_host_statuses_blame_the_host_not_the_connection() {
        // P1-2: 403/404/410/416 mean the host refused / the link is
        // dead or expired. Retrying the same URL cannot help and the
        // user's internet is not at fault; another stream is.
        for message in [
            "HTTP error 401 Unauthorized",
            "HTTP error 403 Forbidden",
            "Server returned 403 Forbidden",
            "HTTP error 404",
            "HTTP/1.1 404 Not Found",
            "410 Gone",
            "HTTP error 410 Gone",
            "HTTP/1.1 416 Range Not Satisfiable",
            "status code: 404",
        ] {
            let kind = classify_failure_message(message);
            assert_eq!(kind, PlaybackErrorKind::HostRejected, "{message}");
            assert_eq!(kind.layer(), ErrorLayer::Host, "{message}");
            assert!(!kind.retryable(), "{message}");
            assert!(
                kind.user_message().contains("another stream"),
                "{message}: {}",
                kind.user_message()
            );
            assert!(
                !kind.user_message().contains("internet"),
                "{message}: {}",
                kind.user_message()
            );
        }
        // A specific host status outranks generic network words in
        // the same message.
        assert_eq!(
            classify_failure_message("HTTP error 403 Forbidden: connection closed"),
            PlaybackErrorKind::HostRejected
        );
        // Transient server errors are the host's, retryable,
        // and never blamed on the user's connection.
        let busy = classify_failure_message("HTTP error 503 Service Unavailable");
        assert_eq!(busy, PlaybackErrorKind::ServerError);
        assert_eq!(busy.layer(), ErrorLayer::Host);
        assert!(busy.retryable());
        assert!(!busy.user_message().contains("internet"));
    }

    #[test]
    fn status_digits_without_status_context_are_not_evidence() {
        // P1-2: bare digit substrings (ports, byte counts, ids,
        // offsets) must not classify as anything.
        for message in [
            "error opening https://x:4030/v",
            "read 404123 bytes, then loading failed",
            "stream id abc403xyz failed",
            "seek to byte offset 416 failed",
            "403",
            "error 4100 opening stream",
        ] {
            assert_eq!(
                classify_failure_message(message),
                PlaybackErrorKind::Unknown,
                "{message}"
            );
        }
    }

    #[test]
    fn decode_and_unsupported_outrank_generic_network_words() {
        // P1-2: specific stream evidence beats generic network
        // words appearing in the same message.
        assert_eq!(
            classify_failure_message("failed to decode: connection reset"),
            PlaybackErrorKind::Decode
        );
        assert_eq!(
            classify_failure_message("unsupported codec over network"),
            PlaybackErrorKind::UnsupportedFormat
        );
        assert_eq!(
            classify_failure_message("corrupt data after network read"),
            PlaybackErrorKind::Decode
        );
        // Pure network evidence still classifies as network.
        assert_eq!(
            classify_failure_message("TLS handshake failed"),
            PlaybackErrorKind::Network
        );
    }

    #[test]
    fn tls_certificate_failures_are_not_retryable_network() {
        // P1-2 leftover: an expired/invalid certificate will fail
        // identically on retry; it is the host's certificate (or a
        // wrong device clock), not a lost connection.
        for message in [
            "TLS handshake failed: certificate expired",
            "SSL certificate problem: certificate has expired",
            "TLS certificate verification failed",
            "certificate verify failed",
            "self-signed certificate",
            "invalid certificate",
            "untrusted certificate",
            "certificate is not trusted",
            "certificate name mismatch",
            "certificate expired: connection closed",
        ] {
            let kind = classify_failure_message(message);
            assert_eq!(kind, PlaybackErrorKind::CertificateInvalid, "{message}");
            assert_eq!(kind.layer(), ErrorLayer::Host, "{message}");
            assert!(!kind.retryable(), "{message}");
            assert!(
                kind.user_message().contains("certificate"),
                "{message}: {}",
                kind.user_message()
            );
            assert!(
                kind.user_message().contains("another stream"),
                "{message}: {}",
                kind.user_message()
            );
            assert!(
                !kind.user_message().contains("internet"),
                "{message}: {}",
                kind.user_message()
            );
        }
        // A bare TLS/handshake failure or a healthy certificate
        // mention stays transient network evidence.
        for message in [
            "TLS handshake failed",
            "certificate loaded, then connection reset by peer",
        ] {
            let kind = classify_failure_message(message);
            assert_eq!(kind, PlaybackErrorKind::Network, "{message}");
            assert!(kind.retryable(), "{message}");
        }
    }

    #[test]
    fn bare_version_does_not_guess_api_incompatible() {
        // P1-2 leftover: untagged reasons mentioning `version`
        // without incompatibility context must not tell the user
        // to reinstall for an incompatible engine.
        for reason in [
            "libmpv failed to initialize: version check ok",
            "libmpv version 2.0 loaded",
        ] {
            let err = EngineError::Unavailable(reason.to_owned());
            assert_eq!(
                classify_engine_error(&err),
                PlaybackErrorKind::EngineUnavailable(UnavailableCause::Other),
                "{reason}"
            );
        }
        for reason in [
            "client API version mismatch",
            "incompatible version of libmpv",
            "wrong version of libmpv-2.dll",
            "unsupported client api version",
        ] {
            let err = EngineError::Unavailable(reason.to_owned());
            assert_eq!(
                classify_engine_error(&err),
                PlaybackErrorKind::EngineUnavailable(UnavailableCause::ApiIncompatible),
                "{reason}"
            );
        }
        // Missing symbols is the specific evidence here, not a
        // missing DLL file, even though both words appear.
        let err = EngineError::Unavailable("dll missing symbols version mismatch".to_owned());
        assert_eq!(
            classify_engine_error(&err),
            PlaybackErrorKind::EngineUnavailable(UnavailableCause::SymbolsMissing)
        );
    }

    #[test]
    fn command_rejections_and_stall_timeouts_are_produced() {
        // P1-2 leftover: these kinds existed but no classifier
        // produced them. Phrases mirror the real producers
        // (engine trait defaults, libmpv argument validation,
        // recovery watchdog give-up reasons).
        for message in [
            "pause rejected",
            "property unavailable",
            "audio track selection is not supported by this engine",
            "subtitle delay is not supported by this engine",
            "invalid property value",
            "invalid command argument",
        ] {
            let kind = classify_failure_message(message);
            assert_eq!(kind, PlaybackErrorKind::CommandRejected, "{message}");
            assert!(!kind.retryable(), "{message}");
            assert!(
                !kind.user_message().contains("another stream"),
                "{message}: {}",
                kind.user_message()
            );
        }
        for message in [
            "Playback stalled and could not recover. Try again, or pick another stream.",
            "The picture froze and could not recover. Try a different stream for this title.",
            "The stream did not start loading. Check your connection, or try another stream.",
            "Playback could not start for this stream. Try a different stream for this title.",
            "stall timeout",
        ] {
            let kind = classify_failure_message(message);
            assert_eq!(kind, PlaybackErrorKind::StallTimeout, "{message}");
            assert!(kind.retryable(), "{message}");
        }
        // Guards: rejection/stall words without that context keep
        // their existing classification.
        assert_eq!(
            classify_failure_message("connection rejected by host"),
            PlaybackErrorKind::Network
        );
        assert_eq!(
            classify_failure_message("unsupported codec"),
            PlaybackErrorKind::UnsupportedFormat
        );
        assert_eq!(
            classify_failure_message("connection timed out"),
            PlaybackErrorKind::Network
        );
        assert_eq!(
            classify_failure_message("libmpv installed, connection reset by peer"),
            PlaybackErrorKind::Network
        );
    }

    #[test]
    fn only_terminal_end_file_stops_playback_spi24() {
        // Benign raw errors / unknown ids / log messages: never fatal.
        for id in [mpv_event::LOG_MESSAGE, mpv_event::START_FILE, 99, -16] {
            assert_eq!(classify_mpv_event(id, None), MpvEventClass::Benign);
        }
        for reason in [
            mpv_end_reason::STOP,
            mpv_end_reason::QUIT,
            mpv_end_reason::REDIRECT,
        ] {
            assert_eq!(
                classify_mpv_event(mpv_event::END_FILE, Some(reason)),
                MpvEventClass::Benign
            );
        }
        assert_eq!(
            classify_mpv_event(mpv_event::END_FILE, Some(mpv_end_reason::EOF)),
            MpvEventClass::Ended
        );
        assert_eq!(
            classify_mpv_event(mpv_event::END_FILE, Some(mpv_end_reason::ERROR)),
            MpvEventClass::TerminalError
        );
        assert_eq!(
            classify_mpv_event(mpv_event::END_FILE, None),
            MpvEventClass::Benign
        );
    }

    #[test]
    fn playback_kinds_delegate_to_core_user_error_taxonomy() {
        use lighthouse_core::{ErrorLayer as CoreLayer, UserError, UserErrorKind};

        // Every playback kind (each unavailable cause included)
        // maps to exactly one core kind; layer/retryable are the
        // core values, and the message is the core message except
        // for engine causes, where the player knows the specific
        // remedy core's generic message cannot state.
        let cases: &[(PlaybackErrorKind, UserErrorKind, Option<&str>)] = &[
            (
                PlaybackErrorKind::EngineUnavailable(UnavailableCause::LibraryMissing),
                UserErrorKind::EngineUnavailable,
                Some("missing"),
            ),
            (
                PlaybackErrorKind::EngineUnavailable(UnavailableCause::LibraryUnloadable),
                UserErrorKind::EngineUnavailable,
                Some("could not be loaded"),
            ),
            (
                PlaybackErrorKind::EngineUnavailable(UnavailableCause::SymbolsMissing),
                UserErrorKind::EngineUnavailable,
                Some("incompatible version"),
            ),
            (
                PlaybackErrorKind::EngineUnavailable(UnavailableCause::ApiIncompatible),
                UserErrorKind::EngineUnavailable,
                Some("incompatible version"),
            ),
            (
                PlaybackErrorKind::EngineUnavailable(UnavailableCause::InitFailed),
                UserErrorKind::EngineUnavailable,
                Some("could not start"),
            ),
            (
                PlaybackErrorKind::EngineUnavailable(UnavailableCause::NotBuiltIn),
                UserErrorKind::EngineUnavailable,
                Some("not included in this build"),
            ),
            (
                PlaybackErrorKind::EngineUnavailable(UnavailableCause::Other),
                UserErrorKind::EngineUnavailable,
                Some("unavailable right now"),
            ),
            (
                PlaybackErrorKind::HostRejected,
                UserErrorKind::HostRejected,
                None,
            ),
            (
                PlaybackErrorKind::CertificateInvalid,
                UserErrorKind::CertificateInvalid,
                None,
            ),
            (
                PlaybackErrorKind::RateLimited,
                UserErrorKind::RateLimited,
                None,
            ),
            (
                PlaybackErrorKind::ServerError,
                UserErrorKind::ServerError,
                None,
            ),
            (PlaybackErrorKind::Network, UserErrorKind::Network, None),
            (PlaybackErrorKind::Decode, UserErrorKind::Decode, None),
            (
                PlaybackErrorKind::UnsupportedFormat,
                UserErrorKind::UnsupportedFormat,
                None,
            ),
            (
                PlaybackErrorKind::StallTimeout,
                UserErrorKind::StallTimeout,
                None,
            ),
            (
                PlaybackErrorKind::CommandRejected,
                UserErrorKind::CommandRejected,
                None,
            ),
            (PlaybackErrorKind::Unknown, UserErrorKind::Unknown, None),
        ];
        for &(kind, core_kind, cause_needle) in cases {
            let user = kind.user_error();
            assert_eq!(user, UserError::new(core_kind), "{kind:?}");
            assert_eq!(UserError::from(kind), user, "{kind:?}");
            assert_eq!(UserErrorKind::from(kind), core_kind, "{kind:?}");
            assert_eq!(kind.retryable(), user.retryable(), "{kind:?}");
            assert_eq!(
                kind.layer(),
                ErrorLayer::from(user.layer()),
                "{kind:?} layer delegates to core"
            );
            assert_eq!(
                CoreLayer::from(kind.layer()),
                user.layer(),
                "{kind:?} layer round-trips to core"
            );
            match cause_needle {
                Some(needle) => assert!(
                    kind.user_message().contains(needle),
                    "{kind:?}: {}",
                    kind.user_message()
                ),
                None => assert_eq!(kind.user_message(), user.user_message(), "{kind:?}"),
            }
        }
        // Core attributes a rejected command to the engine, not
        // to an unknown layer.
        assert_eq!(
            PlaybackErrorKind::CommandRejected.layer(),
            ErrorLayer::Engine
        );
    }

    #[test]
    fn error_layer_conversions_are_honest_about_unshared_layers() {
        use lighthouse_core::ErrorLayer as CoreLayer;

        for (player, core) in [
            (ErrorLayer::Engine, CoreLayer::Engine),
            (ErrorLayer::Host, CoreLayer::Host),
            (ErrorLayer::Network, CoreLayer::Network),
            (ErrorLayer::Stream, CoreLayer::Stream),
            (ErrorLayer::Unknown, CoreLayer::Unknown),
        ] {
            assert_eq!(CoreLayer::from(player), core);
            assert_eq!(ErrorLayer::from(core), player);
        }
        // No core counterpart / no player counterpart: honestly
        // unattributed, never guessed into a shared layer.
        assert_eq!(CoreLayer::from(ErrorLayer::Display), CoreLayer::Unknown);
        for core in [CoreLayer::Addon, CoreLayer::Storage, CoreLayer::Input] {
            assert_eq!(ErrorLayer::from(core), ErrorLayer::Unknown);
        }
    }

    #[test]
    fn delegated_user_error_never_leaks_producer_text() {
        // Producer strings can carry a stream URL, token, host, or
        // internal [tag]; none may reach the delegated core error
        // (message, Display, or Debug) or the player's message.
        for error in [
            EngineError::Unavailable(
                "[dll-missing] C:\\secret\\libmpv-2.dll token=sekrit".to_owned(),
            ),
            EngineError::CommandFailed(
                "HTTP error 403 Forbidden https://host.example/v?token=sekrit".to_owned(),
            ),
            EngineError::CommandFailed(
                "certificate expired for host.example token=sekrit".to_owned(),
            ),
        ] {
            let kind = classify_engine_error(&error);
            let user = kind.user_error();
            for rendered in [
                kind.user_message().to_owned(),
                user.user_message().to_owned(),
                user.to_string(),
                format!("{user:?}"),
            ] {
                for leak in ["sekrit", "host.example", "https://", "[dll-", "token="] {
                    assert!(!rendered.contains(leak), "{leak} leaked in {rendered}");
                }
            }
        }
    }
    #[test]
    fn rate_limit_and_server_errors_blame_the_host_not_the_connection() {
        for message in [
            "HTTP error 429 Too Many Requests",
            "429 Too Many Requests",
            "rate limit exceeded",
        ] {
            let kind = classify_failure_message(message);
            assert_eq!(kind, PlaybackErrorKind::RateLimited, "{message}");
            assert_eq!(kind.layer(), ErrorLayer::Host, "{message}");
            assert!(kind.retryable(), "{message}");
            assert!(!kind.user_message().contains("internet"), "{message}");
        }
        for message in [
            "HTTP error 500 Internal Server Error",
            "502 Bad Gateway",
            "HTTP/1.1 504 Gateway Timeout",
            "status code: 503",
        ] {
            let kind = classify_failure_message(message);
            assert_eq!(kind, PlaybackErrorKind::ServerError, "{message}");
            assert_eq!(kind.layer(), ErrorLayer::Host, "{message}");
            assert!(kind.retryable(), "{message}");
            assert!(!kind.user_message().contains("internet"), "{message}");
        }
        // Bare digits / ports are not a status, for these too.
        for message in ["error opening https://x:4290/v", "read 503123 bytes"] {
            assert_eq!(
                classify_failure_message(message),
                PlaybackErrorKind::Unknown,
                "{message}"
            );
        }
        // DNS failures name the connection, not a dead link.
        for message in [
            "Temporary failure in name resolution",
            "Name or service not known",
        ] {
            assert_eq!(
                classify_failure_message(message),
                PlaybackErrorKind::Network,
                "{message}"
            );
        }
    }

    #[test]
    fn user_facing_message_is_clear_and_http_honest() {
        // Host refusal: blamed on the link/host, never the
        // user's connection, and the raw status/URL never shows.
        let msg = user_facing_failure_message(
            "HTTP error 403 Forbidden https://host.example/v?token=sekrit",
        );
        assert!(msg.contains("refused or has expired"), "{msg}");
        assert!(msg.contains("another stream"), "{msg}");
        for leak in ["403", "host.example", "sekrit", "internet"] {
            assert!(!msg.contains(leak), "{leak} in {msg}");
        }
        // Rate limit / server error: host's, wait-and-retry.
        assert!(
            user_facing_failure_message("HTTP error 429 Too Many Requests").contains("slow down")
        );
        assert!(
            user_facing_failure_message("HTTP error 503 Service Unavailable")
                .contains("host ran into a problem")
        );
        // Generic mpv terminal string: clear stream sentence,
        // not the raw producer text.
        assert_eq!(
            user_facing_failure_message("loading failed"),
            "This stream could not be played. Try a different stream for this title."
        );
        // Engine-unavailable: cause remedy, no internal tag.
        let msg = user_facing_engine_error(&EngineError::Unavailable(
            "[dll-missing] C:\\secret\\libmpv-2.dll".to_owned(),
        ));
        assert!(msg.contains("missing"), "{msg}");
        assert!(!msg.contains("[dll-") && !msg.contains("secret"), "{msg}");
    }
}
