//! Crash-recovery session snapshot model (BACKLOG #4).
//!
//! The app persists one [`SessionSnapshot`] describing where the
//! user was — last section, open title, playback position — so the
//! next launch can tell a clean exit from a crash and decide
//! whether (and how) to restore. This crate does no I/O and reads
//! no clock: the app/db layers store the serialized value under
//! [`RECOVERY_SESSION_SETTINGS_KEY`] and pass `now_unix_secs` in,
//! which keeps every decision here deterministic and testable.
//!
//! # Persistence protocol (app layer)
//!
//! 1. **Startup:** read the previous snapshot (if any), run
//!    [`decide_restore`], then immediately overwrite it with
//!    [`SessionSnapshot::begin`] for the new session, seeded with
//!    whatever state the restore plan reopens. Writing the new
//!    `Running` marker first means a crash *during* restore is
//!    still detected as unclean next time instead of replaying a
//!    stale plan forever.
//! 2. **While running:** call [`SessionSnapshot::record`] on
//!    section/title/position changes (throttled by the app; a
//!    periodic heartbeat bounds how stale the position can be)
//!    and persist after each call. The snapshot on disk therefore
//!    always says [`ShutdownState::Running`] while the app lives.
//! 3. **Clean exit:** [`SessionSnapshot::mark_clean_shutdown`] and
//!    persist once more. If the process dies before that write —
//!    crash, kill, power loss — the stored snapshot still says
//!    `Running`, which is exactly the unclean-shutdown signal.
//!    There is no separate "crashed" flag to forget to set.
//!
//! # Restore policy
//!
//! [`decide_restore`] is the single place the policy lives:
//!
//! - No snapshot, an invalid one, one from implausibly far in the
//!   future (clock skew beyond [`MAX_CLOCK_SKEW_SECS`]), or one
//!   older than [`MAX_RECOVERY_AGE_SECS`] → fresh start. A week-old
//!   "you were watching…" prompt is noise, not recovery.
//! - Clean shutdown → restore the section (and open title)
//!   quietly, no prompt: the user left deliberately and expects to
//!   land where they were.
//! - Unclean shutdown → same restore, but `prompt_user` is set so
//!   the UI asks first; a crash loop must not trap the user
//!   reopening whatever crashed.
//! - Playback **never autoplays** from a restore, clean or not.
//!   The plan carries a resume position (via
//!   [`WatchProgress::resume_position_secs`], so barely-started
//!   and finished titles start over) for the user to press play
//!   on. A finished title is not reopened at all, and a live
//!   channel never resumes mid-stream.
//!
//! # Shape and versioning
//!
//! Serialized as one JSON object with a `version` field, like
//! [`crate::Preferences`]. A blob whose `version` is newer than
//! [`RECOVERY_SESSION_VERSION`] is rejected on deserialize rather
//! than loaded-and-resaved with unknown fields stripped:
//! downgrading must not destroy a newer build's snapshot. All
//! strings are length-bounded and every invariant is re-checked
//! on deserialize, since stored data is untrusted input.

use serde::{Deserialize, Serialize};

use crate::media::{check_bounded_text, MediaId, MediaKind};
use crate::playback::WatchProgress;
use crate::{ValidationError, ValidationResult};

/// `app_settings` key the serialized [`SessionSnapshot`] lives
/// under.
pub const RECOVERY_SESSION_SETTINGS_KEY: &str = "recovery_session";

/// Current [`SessionSnapshot`] schema version. Bump only for a
/// shape change that defaults/aliases cannot absorb.
pub const RECOVERY_SESSION_VERSION: u32 = 1;

/// Oldest snapshot still worth restoring: 7 days. Past this the
/// snapshot is treated as expired and the app starts fresh —
/// bounded age keeps recovery a "pick up where you left off"
/// feature instead of a time capsule.
pub const MAX_RECOVERY_AGE_SECS: i64 = 7 * 24 * 60 * 60;

/// How far in the future a snapshot's timestamp may sit before it
/// is distrusted (5 minutes of clock skew / NTP correction).
/// Within the tolerance the age clamps to zero; beyond it the
/// snapshot is discarded rather than restored on a broken clock.
pub const MAX_CLOCK_SKEW_SECS: i64 = 5 * 60;

/// Longest accepted session id, in chars. Ids are opaque
/// (UUID-shaped in practice); the bound just caps stored garbage.
pub const MAX_SESSION_ID_CHARS: usize = 64;

/// Longest accepted display title, in chars.
pub const MAX_SESSION_TITLE_CHARS: usize = 256;

/// Longest accepted episode key, in chars (see
/// [`crate::episode_key`]).
pub const MAX_EPISODE_KEY_CHARS: usize = 128;

// ---------------------------------------------------------------------------
// Where the user was
// ---------------------------------------------------------------------------

/// Top-level app section, mirroring the app's navigation. Kept as
/// a core vocabulary type (not the app's UI enum) so the snapshot
/// survives UI refactors; the app maps its sections to and from
/// these, and an unmapped future section simply restores to
/// [`SessionSection::Home`] via `#[serde(other)]`-style handling
/// at the app layer if it ever renames one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSection {
    /// Home / continue-watching landing.
    #[default]
    Home,
    /// Discover / search.
    Discover,
    /// Movies catalog.
    Movies,
    /// Series catalog.
    Series,
    /// Personal library.
    Library,
    /// Extensions / addons.
    Extensions,
    /// Downloads.
    Downloads,
    /// Settings.
    Settings,
}

/// The title open when the snapshot was taken. Identity is the
/// provider-scoped [`MediaId`] (the library/progress key);
/// `display_title` is only for prompt copy ("Resume *Dune*?")
/// before metadata reloads, never an identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "SessionTitleWire", into = "SessionTitleWire")]
pub struct SessionTitle {
    /// Provider-scoped identity of the open title.
    pub media_id: MediaId,
    /// Movie / series / episode / channel. A `Channel` never
    /// resumes at a position (live), whatever progress says.
    pub kind: MediaKind,
    /// Human-readable title for restore prompts, trimmed and
    /// bounded to [`MAX_SESSION_TITLE_CHARS`].
    pub display_title: String,
    /// Episode key when a specific episode was open (see
    /// [`crate::episode_key`]); `None` for movies and for a
    /// series page with no episode selected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_key: Option<String>,
}

impl SessionTitle {
    /// Creates a validated title, trimming the display title.
    pub fn new(
        media_id: MediaId,
        kind: MediaKind,
        display_title: impl Into<String>,
        episode_key: Option<String>,
    ) -> ValidationResult<Self> {
        let title = Self {
            media_id,
            kind,
            display_title: display_title.into().trim().to_owned(),
            episode_key: episode_key.map(|key| key.trim().to_owned()),
        };
        title.validate()?;
        Ok(title)
    }

    /// Re-checks every bound; called on deserialize (via the
    /// snapshot) and after mutating public fields. Display text
    /// gets the same control/bidi screening as media/profile text
    /// ([`check_bounded_text`], CORE-3): the title reaches prompt
    /// and log copy, so newline/ESC/bidi-override injection from a
    /// stored snapshot must not survive. The episode key must be
    /// the canonical [`crate::episode_key`] shape (`s01e02`), not
    /// arbitrary text.
    pub fn validate(&self) -> ValidationResult<()> {
        self.media_id.validate()?;
        if self.display_title.trim() != self.display_title
            || !self.display_title.chars().any(is_visible_char)
        {
            return Err(ValidationError::EmptyField {
                field: "display_title",
            });
        }
        check_bounded_text(
            "display_title",
            &self.display_title,
            MAX_SESSION_TITLE_CHARS,
            false,
        )?;
        if let Some(key) = &self.episode_key {
            check_episode_key(key)?;
        }
        Ok(())
    }
}

/// A character that renders as something: not whitespace and not a
/// zero-width/format character. A title of only format characters
/// (`\u{200b}`…) is an invisible prompt, i.e. empty. Legitimate
/// RTL marks (U+200E/U+200F) inside real text still pass — they
/// just cannot be the whole title.
fn is_visible_char(c: char) -> bool {
    !c.is_whitespace()
        && !matches!(
            c,
            '\u{00ad}' | '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}'
        )
}

/// Canonical episode key: exactly what [`crate::episode_key`]
/// formats — `s` + zero-padded season (0 = specials) + `e` +
/// zero-padded episode (>= 1), within the media bounds. Anything
/// else (`../../x`, `S01E01`, `s1e1`, `s001e01`) is rejected, so a
/// stored key can be trusted as a lookup key, never a path.
fn check_episode_key(key: &str) -> ValidationResult<()> {
    let invalid = || ValidationError::OutOfRange {
        field: "episode_key",
        // Never echo the rejected value: untrusted stored text.
        value: "not a canonical sXXeYY episode key".to_owned(),
    };
    check_bounded_text("episode_key", key, MAX_EPISODE_KEY_CHARS, false)?;
    let Some((season, episode)) = key.strip_prefix('s').and_then(|rest| rest.split_once('e'))
    else {
        return Err(invalid());
    };
    let parse = |part: &str| -> Option<u32> {
        if part.len() < 2 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    let (Some(season), Some(episode)) = (parse(season), parse(episode)) else {
        return Err(invalid());
    };
    if season > crate::media::MAX_SEASON_NUMBER
        || episode == 0
        || episode > crate::media::MAX_EPISODE_NUMBER
        || crate::episode_key(season, episode) != key
    {
        return Err(invalid());
    }
    Ok(())
}

/// Stored form of [`SessionTitle`]: deserialize trims title/key
/// and re-validates, so a stored `"  Dune  "` / `" s01e01 "`
/// normalizes instead of round-tripping verbatim (CORE-3).
#[derive(Serialize, Deserialize)]
struct SessionTitleWire {
    media_id: MediaId,
    kind: MediaKind,
    display_title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    episode_key: Option<String>,
}

impl TryFrom<SessionTitleWire> for SessionTitle {
    type Error = ValidationError;

    fn try_from(wire: SessionTitleWire) -> ValidationResult<Self> {
        Self::new(
            wire.media_id,
            wire.kind,
            wire.display_title,
            wire.episode_key,
        )
    }
}

impl From<SessionTitle> for SessionTitleWire {
    fn from(title: SessionTitle) -> Self {
        Self {
            media_id: title.media_id,
            kind: title.kind,
            display_title: title.display_title,
            episode_key: title.episode_key,
        }
    }
}

/// Whether the session that wrote the snapshot ended cleanly.
/// `Running` in a *stored* snapshot read at startup means the
/// previous process never reached its clean-exit write: crash,
/// kill, or power loss. That inference is the whole detection
/// mechanism — see the module docs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownState {
    /// Session in progress (or died without marking clean).
    #[default]
    Running,
    /// Session exited through the normal shutdown path.
    Clean,
}

// ---------------------------------------------------------------------------
// The snapshot
// ---------------------------------------------------------------------------

/// One session's restorable state, as persisted. Timestamps are
/// Unix seconds supplied by the caller; this crate reads no
/// clock.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "SessionSnapshotWire", into = "SessionSnapshotWire")]
pub struct SessionSnapshot {
    version: u32,
    /// Opaque id of the session that wrote this snapshot, so the
    /// app can tell its own snapshot from a previous run's (and
    /// log which session crashed).
    pub session_id: String,
    /// When the session started, Unix seconds.
    pub started_at_unix_secs: i64,
    /// When this snapshot was last written, Unix seconds. Age
    /// for expiry is measured from here, not from session start:
    /// a long-running session heartbeating for days is still
    /// fresh when it crashes.
    pub updated_at_unix_secs: i64,
    /// Clean vs (inferred) unclean shutdown.
    pub shutdown: ShutdownState,
    /// Last top-level section.
    pub section: SessionSection,
    /// Open title, if any.
    pub title: Option<SessionTitle>,
    /// Playback position within `title`, if playback had begun.
    /// Requires `title`.
    pub progress: Option<WatchProgress>,
    /// Playback was actively playing (not paused) at snapshot
    /// time. Informs prompt copy only — a restore never
    /// autoplays. Requires `title`.
    pub was_playing: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct SessionSnapshotWire {
    version: u32,
    session_id: String,
    started_at_unix_secs: i64,
    updated_at_unix_secs: i64,
    shutdown: ShutdownState,
    section: SessionSection,
    title: Option<SessionTitle>,
    progress: Option<WatchProgress>,
    was_playing: bool,
}

impl Default for SessionSnapshotWire {
    fn default() -> Self {
        Self {
            version: RECOVERY_SESSION_VERSION,
            session_id: String::new(),
            started_at_unix_secs: 0,
            updated_at_unix_secs: 0,
            shutdown: ShutdownState::default(),
            section: SessionSection::default(),
            title: None,
            progress: None,
            was_playing: false,
        }
    }
}

impl TryFrom<SessionSnapshotWire> for SessionSnapshot {
    type Error = ValidationError;

    fn try_from(wire: SessionSnapshotWire) -> ValidationResult<Self> {
        let snapshot = Self {
            version: wire.version,
            session_id: wire.session_id,
            started_at_unix_secs: wire.started_at_unix_secs,
            updated_at_unix_secs: wire.updated_at_unix_secs,
            shutdown: wire.shutdown,
            section: wire.section,
            title: wire.title,
            progress: wire.progress,
            was_playing: wire.was_playing,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }
}

impl From<SessionSnapshot> for SessionSnapshotWire {
    fn from(snapshot: SessionSnapshot) -> Self {
        Self {
            version: snapshot.version,
            session_id: snapshot.session_id,
            started_at_unix_secs: snapshot.started_at_unix_secs,
            updated_at_unix_secs: snapshot.updated_at_unix_secs,
            shutdown: snapshot.shutdown,
            section: snapshot.section,
            title: snapshot.title,
            progress: snapshot.progress,
            was_playing: snapshot.was_playing,
        }
    }
}

impl SessionSnapshot {
    /// Starts a new session's snapshot in [`ShutdownState::Running`].
    /// Persist this immediately at startup (see module docs).
    pub fn begin(
        session_id: impl Into<String>,
        now_unix_secs: i64,
        section: SessionSection,
    ) -> ValidationResult<Self> {
        let snapshot = Self {
            version: RECOVERY_SESSION_VERSION,
            session_id: session_id.into(),
            started_at_unix_secs: now_unix_secs,
            updated_at_unix_secs: now_unix_secs,
            shutdown: ShutdownState::Running,
            section,
            title: None,
            progress: None,
            was_playing: false,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// Schema version of this value (always
    /// [`RECOVERY_SESSION_VERSION`] for values this build
    /// constructs or accepts).
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Records the current UI/playback state and stamps
    /// `updated_at`. Persist after each call. Rejected after a
    /// clean shutdown (a dead session must not resurrect itself
    /// as `Running`) and if time moves backwards past the last
    /// write (a stale writer must not rewind the snapshot).
    pub fn record(
        &mut self,
        now_unix_secs: i64,
        section: SessionSection,
        title: Option<SessionTitle>,
        progress: Option<WatchProgress>,
        was_playing: bool,
    ) -> ValidationResult<()> {
        if self.shutdown == ShutdownState::Clean {
            return Err(ValidationError::OutOfRange {
                field: "shutdown",
                value: "record after clean shutdown".to_owned(),
            });
        }
        if now_unix_secs < self.updated_at_unix_secs {
            return Err(ValidationError::OutOfRange {
                field: "updated_at_unix_secs",
                value: now_unix_secs.to_string(),
            });
        }
        // Validate the candidate before mutating, so a rejected
        // record leaves the last good snapshot intact.
        let mut candidate = self.clone();
        candidate.updated_at_unix_secs = now_unix_secs;
        candidate.section = section;
        candidate.title = title;
        candidate.progress = progress;
        candidate.was_playing = was_playing;
        candidate.validate()?;
        *self = candidate;
        Ok(())
    }

    /// Marks the clean-exit write. Idempotent: a second call
    /// (double shutdown path) keeps the first clean stamp.
    pub fn mark_clean_shutdown(&mut self, now_unix_secs: i64) -> ValidationResult<()> {
        if self.shutdown == ShutdownState::Clean {
            return Ok(());
        }
        if now_unix_secs < self.updated_at_unix_secs {
            return Err(ValidationError::OutOfRange {
                field: "updated_at_unix_secs",
                value: now_unix_secs.to_string(),
            });
        }
        self.shutdown = ShutdownState::Clean;
        self.updated_at_unix_secs = now_unix_secs;
        self.was_playing = false;
        Ok(())
    }

    /// Age of the snapshot at `now_unix_secs`, clamped to zero
    /// within clock-skew tolerance. `None` when the timestamp is
    /// implausibly far in the future (beyond
    /// [`MAX_CLOCK_SKEW_SECS`]) and the snapshot is untrustworthy.
    pub fn age_secs(&self, now_unix_secs: i64) -> Option<i64> {
        let age = now_unix_secs.checked_sub(self.updated_at_unix_secs)?;
        if age < -MAX_CLOCK_SKEW_SECS {
            None
        } else {
            Some(age.max(0))
        }
    }

    /// Re-checks every invariant; called on deserialize and
    /// before persisting after mutating public fields.
    pub fn validate(&self) -> ValidationResult<()> {
        if self.version == 0 || self.version > RECOVERY_SESSION_VERSION {
            return Err(ValidationError::OutOfRange {
                field: "recovery_session_version",
                value: self.version.to_string(),
            });
        }
        if self.session_id.trim().is_empty() {
            return Err(ValidationError::EmptyField {
                field: "session_id",
            });
        }
        check_bounded_text("session_id", &self.session_id, MAX_SESSION_ID_CHARS, false)?;
        if !self
            .session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(ValidationError::OutOfRange {
                field: "session_id",
                value: self.session_id.clone(),
            });
        }
        for (field, value) in [
            ("started_at_unix_secs", self.started_at_unix_secs),
            ("updated_at_unix_secs", self.updated_at_unix_secs),
        ] {
            if value <= 0 {
                return Err(ValidationError::OutOfRange {
                    field,
                    value: value.to_string(),
                });
            }
        }
        if self.updated_at_unix_secs < self.started_at_unix_secs {
            return Err(ValidationError::OutOfRange {
                field: "updated_at_unix_secs",
                value: self.updated_at_unix_secs.to_string(),
            });
        }
        if let Some(title) = &self.title {
            title.validate()?;
        }
        if let Some(progress) = &self.progress {
            progress.validate()?;
            if self.title.is_none() {
                return Err(ValidationError::OutOfRange {
                    field: "progress",
                    value: "progress without a title".to_owned(),
                });
            }
        }
        if self.was_playing && self.title.is_none() {
            return Err(ValidationError::OutOfRange {
                field: "was_playing",
                value: "playing without a title".to_owned(),
            });
        }
        if self.shutdown == ShutdownState::Clean && self.was_playing {
            return Err(ValidationError::OutOfRange {
                field: "was_playing",
                value: "playing after clean shutdown".to_owned(),
            });
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Detection + restore decision
// ---------------------------------------------------------------------------

/// How the previous session ended, as inferred at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviousShutdown {
    /// No snapshot was stored (first run, or it was cleared).
    NoPrevious,
    /// Previous session marked its clean exit.
    Clean,
    /// Previous snapshot still said `Running`: crash, kill, or
    /// power loss.
    Unclean,
}

/// Classifies a stored snapshot's shutdown. Purely the marker
/// check — age/expiry is [`decide_restore`]'s job, so a caller
/// that only wants "did we crash?" for telemetry gets it even
/// for an expired snapshot.
pub fn detect_previous_shutdown(previous: Option<&SessionSnapshot>) -> PreviousShutdown {
    match previous {
        None => PreviousShutdown::NoPrevious,
        Some(snapshot) if snapshot.shutdown == ShutdownState::Clean => PreviousShutdown::Clean,
        Some(_) => PreviousShutdown::Unclean,
    }
}

/// Why a launch starts fresh instead of restoring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FreshStartReason {
    /// Nothing was stored.
    NoSnapshot,
    /// Stored snapshot failed validation (corrupt/tampered).
    Invalid,
    /// Snapshot is older than [`MAX_RECOVERY_AGE_SECS`].
    Expired {
        /// Age of the snapshot in seconds.
        age_secs: i64,
    },
    /// Snapshot timestamp is beyond clock-skew tolerance in the
    /// future; the clock (or the data) cannot be trusted.
    FromFuture {
        /// Seconds the snapshot sits ahead of `now`.
        skew_secs: i64,
    },
}

/// What to reopen. Playback never autoplays from a plan: the UI
/// opens the title paused at `resume_position_secs` (or at the
/// start when `None`) and the user presses play.
#[derive(Debug, Clone, PartialEq)]
pub struct RestorePlan {
    /// Section to land on.
    pub section: SessionSection,
    /// Title to reopen, if one was open and is not finished.
    pub title: Option<SessionTitle>,
    /// Position to seek to when the user resumes; `None` =
    /// start from the beginning (barely started, no progress,
    /// or live channel).
    pub resume_position_secs: Option<f64>,
    /// Playback was active when the previous session ended.
    /// Prompt copy only ("You were watching…"), never autoplay.
    pub was_playing: bool,
    /// How the previous session ended.
    pub previous_shutdown: PreviousShutdown,
    /// Ask the user before restoring (unclean shutdown only, so
    /// a crash loop cannot trap them reopening what crashed).
    pub prompt_user: bool,
}

/// The startup decision: restore a plan, or start fresh with a
/// reason the app can log.
#[derive(Debug, Clone, PartialEq)]
pub enum RestoreDecision {
    /// Land on Home with nothing reopened.
    FreshStart(FreshStartReason),
    /// Reopen the previous state per the plan.
    Restore(RestorePlan),
}

/// Decides what a launch should do with the stored snapshot.
/// The one place restore policy lives; see module docs.
pub fn decide_restore(previous: Option<&SessionSnapshot>, now_unix_secs: i64) -> RestoreDecision {
    let Some(snapshot) = previous else {
        return RestoreDecision::FreshStart(FreshStartReason::NoSnapshot);
    };
    if snapshot.validate().is_err() {
        return RestoreDecision::FreshStart(FreshStartReason::Invalid);
    }
    let Some(age_secs) = snapshot.age_secs(now_unix_secs) else {
        return RestoreDecision::FreshStart(FreshStartReason::FromFuture {
            skew_secs: snapshot.updated_at_unix_secs - now_unix_secs,
        });
    };
    if age_secs > MAX_RECOVERY_AGE_SECS {
        return RestoreDecision::FreshStart(FreshStartReason::Expired { age_secs });
    }

    let previous_shutdown = detect_previous_shutdown(previous);
    // A finished title is not reopened (never land in the
    // credits); its section still restores.
    let finished = snapshot.progress.is_some_and(|p| p.is_finished());
    let title = if finished {
        None
    } else {
        snapshot.title.clone()
    };
    let resume_position_secs = match (&title, &snapshot.progress) {
        (Some(title), Some(progress)) if title.kind != MediaKind::Channel => {
            progress.resume_position_secs()
        }
        _ => None,
    };
    // A finished title is dropped above; claiming playback
    // was active with nothing to reopen would be dishonest
    // prompt copy.
    let was_playing = snapshot.was_playing && title.is_some();
    RestoreDecision::Restore(RestorePlan {
        section: snapshot.section,
        title,
        resume_position_secs,
        was_playing,
        previous_shutdown,
        prompt_user: previous_shutdown == PreviousShutdown::Unclean,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn title() -> SessionTitle {
        SessionTitle::new(
            MediaId::new("tmdb", "693134").unwrap(),
            MediaKind::Movie,
            "Dune: Part Two",
            None,
        )
        .unwrap()
    }

    fn playing_snapshot() -> SessionSnapshot {
        let mut snapshot =
            SessionSnapshot::begin("session-1", NOW - 3600, SessionSection::Home).unwrap();
        snapshot
            .record(
                NOW - 60,
                SessionSection::Movies,
                Some(title()),
                Some(WatchProgress::new(1800.0, 9960.0).unwrap()),
                true,
            )
            .unwrap();
        snapshot
    }

    #[test]
    fn unclean_shutdown_prompts_and_resumes_without_autoplay() {
        let snapshot = playing_snapshot();
        assert_eq!(
            detect_previous_shutdown(Some(&snapshot)),
            PreviousShutdown::Unclean
        );
        let RestoreDecision::Restore(plan) = decide_restore(Some(&snapshot), NOW) else {
            panic!("expected restore");
        };
        assert!(plan.prompt_user);
        assert!(plan.was_playing);
        assert_eq!(plan.section, SessionSection::Movies);
        assert_eq!(plan.title, Some(title()));
        assert_eq!(plan.resume_position_secs, Some(1800.0));
        assert_eq!(plan.previous_shutdown, PreviousShutdown::Unclean);
    }

    #[test]
    fn clean_shutdown_restores_quietly() {
        let mut snapshot = playing_snapshot();
        snapshot.mark_clean_shutdown(NOW - 30).unwrap();
        assert!(!snapshot.was_playing, "clean exit clears playing");
        assert_eq!(
            detect_previous_shutdown(Some(&snapshot)),
            PreviousShutdown::Clean
        );
        let RestoreDecision::Restore(plan) = decide_restore(Some(&snapshot), NOW) else {
            panic!("expected restore");
        };
        assert!(!plan.prompt_user);
        assert_eq!(plan.resume_position_secs, Some(1800.0));
    }

    #[test]
    fn no_snapshot_is_fresh_start() {
        assert_eq!(detect_previous_shutdown(None), PreviousShutdown::NoPrevious);
        assert_eq!(
            decide_restore(None, NOW),
            RestoreDecision::FreshStart(FreshStartReason::NoSnapshot)
        );
    }

    #[test]
    fn expired_snapshot_is_fresh_but_still_detects_crash() {
        let snapshot = playing_snapshot();
        let later = NOW - 60 + MAX_RECOVERY_AGE_SECS + 1;
        assert_eq!(
            decide_restore(Some(&snapshot), later),
            RestoreDecision::FreshStart(FreshStartReason::Expired {
                age_secs: MAX_RECOVERY_AGE_SECS + 1
            })
        );
        // Detection is marker-only: telemetry still sees the crash.
        assert_eq!(
            detect_previous_shutdown(Some(&snapshot)),
            PreviousShutdown::Unclean
        );
        // Exactly at the bound still restores.
        let at_bound = NOW - 60 + MAX_RECOVERY_AGE_SECS;
        assert!(matches!(
            decide_restore(Some(&snapshot), at_bound),
            RestoreDecision::Restore(_)
        ));
    }

    #[test]
    fn age_measured_from_last_write_not_session_start() {
        // Session started 30 days ago but heartbeated a minute
        // ago: fresh, not expired.
        let mut snapshot =
            SessionSnapshot::begin("s", NOW - 30 * 24 * 3600, SessionSection::Library).unwrap();
        snapshot
            .record(NOW - 60, SessionSection::Library, None, None, false)
            .unwrap();
        assert_eq!(snapshot.age_secs(NOW), Some(60));
        assert!(matches!(
            decide_restore(Some(&snapshot), NOW),
            RestoreDecision::Restore(_)
        ));
    }

    #[test]
    fn future_snapshot_within_skew_clamps_beyond_it_is_discarded() {
        let mut snapshot = playing_snapshot();
        snapshot.updated_at_unix_secs = NOW + MAX_CLOCK_SKEW_SECS;
        assert_eq!(snapshot.age_secs(NOW), Some(0));
        assert!(matches!(
            decide_restore(Some(&snapshot), NOW),
            RestoreDecision::Restore(_)
        ));
        snapshot.updated_at_unix_secs = NOW + MAX_CLOCK_SKEW_SECS + 1;
        assert_eq!(snapshot.age_secs(NOW), None);
        assert_eq!(
            decide_restore(Some(&snapshot), NOW),
            RestoreDecision::FreshStart(FreshStartReason::FromFuture {
                skew_secs: MAX_CLOCK_SKEW_SECS + 1
            })
        );
    }

    #[test]
    fn finished_title_not_reopened_but_section_restores() {
        let mut snapshot = playing_snapshot();
        snapshot
            .record(
                NOW - 10,
                SessionSection::Movies,
                Some(title()),
                Some(WatchProgress::new(9900.0, 9960.0).unwrap()),
                true,
            )
            .unwrap();
        let RestoreDecision::Restore(plan) = decide_restore(Some(&snapshot), NOW) else {
            panic!("expected restore");
        };
        assert_eq!(plan.title, None);
        assert_eq!(plan.resume_position_secs, None);
        assert!(!plan.was_playing, "no title reopened, nothing was playing");
        assert_eq!(plan.section, SessionSection::Movies);
    }

    #[test]
    fn barely_started_and_live_channel_start_from_beginning() {
        let mut snapshot = playing_snapshot();
        snapshot
            .record(
                NOW - 10,
                SessionSection::Movies,
                Some(title()),
                Some(WatchProgress::new(5.0, 9960.0).unwrap()),
                true,
            )
            .unwrap();
        let RestoreDecision::Restore(plan) = decide_restore(Some(&snapshot), NOW) else {
            panic!("expected restore");
        };
        assert_eq!(plan.title, Some(title()));
        assert_eq!(plan.resume_position_secs, None);

        let channel = SessionTitle::new(
            MediaId::new("iptv", "ch-1").unwrap(),
            MediaKind::Channel,
            "News Live",
            None,
        )
        .unwrap();
        snapshot
            .record(
                NOW - 5,
                SessionSection::Home,
                Some(channel),
                Some(WatchProgress::new(1800.0, 0.0).unwrap()),
                true,
            )
            .unwrap();
        let RestoreDecision::Restore(plan) = decide_restore(Some(&snapshot), NOW) else {
            panic!("expected restore");
        };
        assert!(plan.title.is_some());
        assert_eq!(plan.resume_position_secs, None, "live never resumes");
    }

    #[test]
    fn section_only_snapshot_restores_section() {
        let snapshot = SessionSnapshot::begin("s", NOW - 10, SessionSection::Settings).unwrap();
        let RestoreDecision::Restore(plan) = decide_restore(Some(&snapshot), NOW) else {
            panic!("expected restore");
        };
        assert_eq!(plan.section, SessionSection::Settings);
        assert_eq!(plan.title, None);
        assert_eq!(plan.resume_position_secs, None);
    }

    #[test]
    fn record_rejected_after_clean_shutdown_and_on_rewind() {
        let mut snapshot = playing_snapshot();
        // Rewind: earlier than last write.
        assert!(snapshot
            .record(NOW - 120, SessionSection::Home, None, None, false)
            .is_err());
        snapshot.mark_clean_shutdown(NOW - 30).unwrap();
        assert!(snapshot
            .record(NOW, SessionSection::Home, None, None, false)
            .is_err());
        // Idempotent clean mark keeps the first stamp.
        snapshot.mark_clean_shutdown(NOW).unwrap();
        assert_eq!(snapshot.updated_at_unix_secs, NOW - 30);
    }

    #[test]
    fn rejected_record_leaves_last_good_snapshot_intact() {
        let mut snapshot = playing_snapshot();
        let before = snapshot.clone();
        // Progress without a title is invalid.
        assert!(snapshot
            .record(
                NOW,
                SessionSection::Home,
                None,
                Some(WatchProgress::new(10.0, 100.0).unwrap()),
                false,
            )
            .is_err());
        assert_eq!(snapshot, before);
    }

    #[test]
    fn validation_bounds() {
        assert!(SessionSnapshot::begin("", NOW, SessionSection::Home).is_err());
        assert!(SessionSnapshot::begin("has space", NOW, SessionSection::Home).is_err());
        assert!(SessionSnapshot::begin("x".repeat(65), NOW, SessionSection::Home).is_err());
        assert!(SessionSnapshot::begin("ok", 0, SessionSection::Home).is_err());
        assert!(SessionTitle::new(
            MediaId::new("tmdb", "1").unwrap(),
            MediaKind::Movie,
            "   ",
            None
        )
        .is_err());
        assert!(SessionTitle::new(
            MediaId::new("tmdb", "1").unwrap(),
            MediaKind::Movie,
            "x".repeat(MAX_SESSION_TITLE_CHARS + 1),
            None
        )
        .is_err());
        // Display title is trimmed at construction.
        let trimmed = SessionTitle::new(
            MediaId::new("tmdb", "1").unwrap(),
            MediaKind::Movie,
            "  Dune  ",
            None,
        )
        .unwrap();
        assert_eq!(trimmed.display_title, "Dune");
    }

    #[test]
    fn invalid_stored_snapshot_decides_fresh() {
        let mut snapshot = playing_snapshot();
        snapshot.was_playing = true;
        snapshot.title = None;
        snapshot.progress = None;
        assert_eq!(
            decide_restore(Some(&snapshot), NOW),
            RestoreDecision::FreshStart(FreshStartReason::Invalid)
        );
    }

    #[test]
    fn serde_round_trip_and_version_gate() {
        let snapshot = playing_snapshot();
        let json = serde_json::to_string(&snapshot).unwrap();
        assert!(json.contains("\"version\":1"), "{json}");
        assert!(json.contains("\"shutdown\":\"running\""), "{json}");
        assert!(json.contains("\"section\":\"movies\""), "{json}");
        let back: SessionSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(back, snapshot);
        assert_eq!(back.version(), RECOVERY_SESSION_VERSION);

        // Newer/zero versions rejected, not silently stripped.
        let future = json.replace("\"version\":1", "\"version\":99");
        assert!(serde_json::from_str::<SessionSnapshot>(&future).is_err());
        let zero = json.replace("\"version\":1", "\"version\":0");
        assert!(serde_json::from_str::<SessionSnapshot>(&zero).is_err());
        // Corrupt invariants rejected on deserialize.
        let corrupt = json.replace("\"was_playing\":true", "\"was_playing\":true,\"x\":1");
        assert!(serde_json::from_str::<SessionSnapshot>(&corrupt).is_ok());
        let no_title = json.replace(
            &format!("\"title\":{}", serde_json::to_string(&title()).unwrap()),
            "\"title\":null",
        );
        assert!(
            serde_json::from_str::<SessionSnapshot>(&no_title).is_err(),
            "progress/playing without title must not deserialize"
        );
    }

    #[test]
    fn core3_title_and_episode_key_reject_control_and_bidi() {
        let id = || MediaId::new("tmdb", "1").unwrap();
        for bad in [
            "Dune\nFAKE LOG",
            "Dune\u{1b}[31mRED",
            "Dune\u{202e}evil",
            "Dune\u{202a}evil",
            "Dune\tTab",
            "\u{202e}\u{200b}",
            "\u{200b}\u{200b}",
            "Dune\u{0}",
        ] {
            assert!(
                SessionTitle::new(id(), MediaKind::Movie, bad, None).is_err(),
                "accepted {bad:?}"
            );
        }
        for bad_key in [
            "  \n\u{202e}../../x  ",
            "../../x",
            "bogus!!",
            "s1e1",
            "s01e00",
            "S01E01",
            "s001e01",
        ] {
            assert!(
                SessionTitle::new(id(), MediaKind::Episode, "Ep", Some(bad_key.to_owned()))
                    .is_err(),
                "accepted episode key {bad_key:?}"
            );
        }
        // Canonical keys pass; constructor trims title and key.
        let ok = SessionTitle::new(
            id(),
            MediaKind::Episode,
            "  Dune  ",
            Some("  s01e01  ".to_owned()),
        )
        .unwrap();
        assert_eq!(ok.display_title, "Dune");
        assert_eq!(ok.episode_key.as_deref(), Some("s01e01"));
        assert!(SessionTitle::new(id(), MediaKind::Episode, "Ep", Some("s00e01".into())).is_ok());
        assert!(
            SessionTitle::new(id(), MediaKind::Episode, "Ep", Some("s100e1000".into())).is_ok()
        );
    }

    #[test]
    fn core3_deserialize_trims_and_screens_stored_text() {
        let json = r#"{"media_id":{"provider":"tmdb","external_id":"1"},"kind":"episode","display_title":"  Dune  ","episode_key":" s01e01 "}"#;
        let title: SessionTitle = serde_json::from_str(json).unwrap();
        assert_eq!(title.display_title, "Dune");
        assert_eq!(title.episode_key.as_deref(), Some("s01e01"));
        for bad in [
            r#"{"media_id":{"provider":"tmdb","external_id":"1"},"kind":"movie","display_title":"Dune\u202eevil"}"#,
            r#"{"media_id":{"provider":"tmdb","external_id":"1"},"kind":"movie","display_title":"Dune\nFAKE"}"#,
            r#"{"media_id":{"provider":"tmdb","external_id":"1"},"kind":"episode","display_title":"Ep","episode_key":"../../x"}"#,
        ] {
            assert!(
                serde_json::from_str::<SessionTitle>(bad).is_err(),
                "accepted {bad}"
            );
        }
    }
}
