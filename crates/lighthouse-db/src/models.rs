//! Row-shaped structs for data that lives only in the database layer
//! (domain types themselves come from `lighthouse-core`).

use lighthouse_core::{MediaId, MediaItem, SmartCollectionRules, WatchProgress};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A stored playback-progress row.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackRecord {
    /// Profile the progress belongs to.
    pub profile_id: Uuid,
    /// Movie/series the progress belongs to.
    pub media_id: MediaId,
    /// `(season, episode)` for series progress; `None` for movies.
    pub episode: Option<(u32, u32)>,
    /// Position/duration.
    pub progress: WatchProgress,
    /// Unix seconds of the last update.
    pub updated_at: i64,
}

/// One "continue watching" entry: the item plus where playback left off.
#[derive(Debug, Clone, PartialEq)]
pub struct ContinueWatchingItem {
    /// The movie/series to resume (full catalog metadata).
    pub media: MediaItem,
    /// `(season, episode)` to resume at, for series.
    pub episode: Option<(u32, u32)>,
    /// Position/duration.
    pub progress: WatchProgress,
    /// Unix seconds of the last update; entries sort by this, newest first.
    pub updated_at: i64,
}

/// One stored playback-progress record with its full media item, as
/// returned by `Database::list_all_playback_progress`.
///
/// Unlike [`ContinueWatchingItem`] this is the raw set: finished,
/// unstarted, unknown-duration, and dismissed records are all
/// included, newest first. Callers derive their filters from
/// `progress` with the core finished clamp — watched is
/// `progress.is_finished()`, unfinished/in-progress is
/// `progress.is_in_progress()` — so the Library watched/unfinished
/// filters and continue-watching can never disagree about what
/// "finished" means.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackProgressEntry {
    /// The movie/series the progress belongs to (full catalog
    /// metadata, keyed by the requested/library ID).
    pub media: MediaItem,
    /// `(season, episode)` for series progress; `None` for movies.
    pub episode: Option<(u32, u32)>,
    /// Position/duration.
    pub progress: WatchProgress,
    /// Unix seconds of the last update; entries sort by this, newest
    /// first.
    pub updated_at: i64,
}

/// A continue-watching dismissal tombstone: the user removed this card
/// without deleting its playback progress.
///
/// `episode` is the card's episode (`None` for a movie / series-level
/// card, including a dismissed next-up card's successor episode when
/// `Some`). `position_secs` snapshots the progress at dismissal time;
/// the card resurfaces once playback advances well beyond it (see
/// `Database::continue_watching`). Undoing a dismissal deletes the row.
#[derive(Debug, Clone, PartialEq)]
pub struct ContinueWatchingDismissal {
    /// Profile the dismissal belongs to.
    pub profile_id: Uuid,
    /// Movie/series whose card was dismissed.
    pub media_id: MediaId,
    /// `(season, episode)` of the dismissed card; `None` for
    /// movie/series-level cards.
    pub episode: Option<(u32, u32)>,
    /// Playback position (seconds) when the card was dismissed.
    pub position_secs: f64,
    /// Unix seconds when the card was dismissed.
    pub dismissed_at: i64,
}

/// An installed extension (addon) as recorded in the database.
///
/// This is only the install record; manifest parsing and transport live in
/// the addon crate.
///
/// Secret-bearing (C5): `manifest_url` / `transport_url` carry the
/// addon's config token in their path, and `manifest_json` may embed
/// it too. `Debug` is therefore implemented manually below and
/// prints those fields presence-only — never derive it. `Serialize`
/// is kept deliberately: it is the persistence/cache path and must
/// round-trip the record intact, which also means a serialized
/// record is as sensitive as the database row itself and must never
/// be logged or put in a support bundle.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledExtension {
    /// Stable extension id from its manifest.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Installed version string.
    pub version: String,
    /// URL the manifest was fetched from, if installed remotely.
    pub manifest_url: Option<String>,
    /// Base URL requests are sent to, if it has one.
    pub transport_url: Option<String>,
    /// Raw manifest JSON as fetched at install/refresh time, so catalog
    /// definitions survive restarts without a network round-trip.
    /// `None` for records created before schema v2 / without a manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_json: Option<String>,
    /// Whether the extension is currently enabled.
    pub enabled: bool,
    /// Unix seconds when first installed.
    pub installed_at: i64,
    /// Unix seconds of the last change.
    pub updated_at: i64,
}

impl std::fmt::Debug for InstalledExtension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // C5: token-bearing URLs and raw manifest JSON are
        // presence-only. This crate has no URL redactor (that lives
        // in lighthouse-addon, which must not become a dependency of the
        // DB layer), and presence is all diagnosis needs here —
        // callers that display a URL redact it at their boundary
        // (see `ExtensionInfo` in lighthouse-metadata).
        f.debug_struct("InstalledExtension")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("version", &self.version)
            .field("manifest_url_present", &self.manifest_url.is_some())
            .field("transport_url_present", &self.transport_url.is_some())
            .field("manifest_json_present", &self.manifest_json.is_some())
            .field("enabled", &self.enabled)
            .field("installed_at", &self.installed_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl InstalledExtension {
    /// Creates an enabled install record stamped at `now` (Unix seconds).
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        version: impl Into<String>,
        now: i64,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            version: version.into(),
            manifest_url: None,
            transport_url: None,
            manifest_json: None,
            enabled: true,
            installed_at: now,
            updated_at: now,
        }
    }
}

/// Coarse category of an extension's last failure (schema v7).
///
/// Deliberately a closed enum, never free text: addon error strings
/// can embed config-token URLs, so health persistence must not become
/// a second place secrets are stored or shown. Callers map their
/// transport/service error onto one of these at record time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionErrorKind {
    /// DNS/TLS/connect/other transport failure.
    Network,
    /// The addon did not answer within the deadline.
    Timeout,
    /// The addon answered with a non-success HTTP status.
    HttpStatus,
    /// The addon answered, but not with the expected JSON shape.
    InvalidResponse,
    /// The fetched manifest failed validation.
    InvalidManifest,
    /// The addon response exceeded the transport size ceiling.
    ResponseTooLarge,
    /// The addon does not declare the requested capability.
    Unsupported,
    /// Anything else; no detail is retained.
    Unknown,
}

impl ExtensionErrorKind {
    /// Stable storage spelling (the `extension_health` CHECK list).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Timeout => "timeout",
            Self::HttpStatus => "http_status",
            Self::InvalidResponse => "invalid_response",
            Self::InvalidManifest => "invalid_manifest",
            Self::ResponseTooLarge => "response_too_large",
            Self::Unsupported => "unsupported",
            Self::Unknown => "unknown",
        }
    }

    /// Parse a stored spelling; `None` for anything unrecognized
    /// (corrupt/foreign rows are skipped by list queries, never
    /// guessed at).
    pub fn from_stored(value: &str) -> Option<Self> {
        Some(match value {
            "network" => Self::Network,
            "timeout" => Self::Timeout,
            "http_status" => Self::HttpStatus,
            "invalid_response" => Self::InvalidResponse,
            "invalid_manifest" => Self::InvalidManifest,
            "response_too_large" => Self::ResponseTooLarge,
            "unsupported" => Self::Unsupported,
            "unknown" => Self::Unknown,
            _ => return None,
        })
    }
}

/// Persisted reachability/health of one installed extension
/// (schema v7): when it last answered, when it last failed and how,
/// and how many failures have accumulated since the last success.
/// One row per extension, created on first recorded outcome; an
/// extension with no row has simply never been checked. This is
/// bookkeeping only — recording health never enables, disables, or
/// otherwise changes the install record; backoff/circuit-breaker
/// policy belongs to the caller that owns the fan-out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionHealth {
    /// Extension this row belongs to (`installed_extensions.id`).
    pub extension_id: String,
    /// Unix seconds of the most recent recorded outcome.
    pub last_checked_at: i64,
    /// Unix seconds of the most recent success, if any.
    pub last_success_at: Option<i64>,
    /// Unix seconds of the most recent failure, if any.
    pub last_failure_at: Option<i64>,
    /// Failures since the last success (saturating, never negative).
    pub consecutive_failures: i64,
    /// Category of the most recent failure; cleared on success.
    pub last_error_kind: Option<ExtensionErrorKind>,
}

impl ExtensionHealth {
    /// True when the latest recorded outcome was a success.
    pub fn is_healthy(&self) -> bool {
        self.consecutive_failures == 0 && self.last_success_at.is_some()
    }

    /// True after at least `threshold` consecutive failures — the
    /// input a caller-side degraded/circuit-breaker policy needs.
    /// A non-positive threshold is treated as 1 (any failure).
    pub fn is_degraded(&self, threshold: i64) -> bool {
        self.consecutive_failures >= threshold.max(1)
    }
}

/// Lifecycle state of a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    /// Waiting to start.
    Queued,
    /// Actively downloading.
    Downloading,
    /// Paused by the user.
    Paused,
    /// Finished successfully.
    Completed,
    /// Failed with an error.
    Failed,
    /// Cancelled by the user.
    Cancelled,
}

impl DownloadStatus {
    /// Stable lowercase identifier, as stored in the database.
    pub fn as_str(self) -> &'static str {
        match self {
            DownloadStatus::Queued => "queued",
            DownloadStatus::Downloading => "downloading",
            DownloadStatus::Paused => "paused",
            DownloadStatus::Completed => "completed",
            DownloadStatus::Failed => "failed",
            DownloadStatus::Cancelled => "cancelled",
        }
    }

    pub(crate) fn from_db(s: &str) -> crate::Result<Self> {
        match s {
            "queued" => Ok(DownloadStatus::Queued),
            "downloading" => Ok(DownloadStatus::Downloading),
            "paused" => Ok(DownloadStatus::Paused),
            "completed" => Ok(DownloadStatus::Completed),
            "failed" => Ok(DownloadStatus::Failed),
            "cancelled" => Ok(DownloadStatus::Cancelled),
            other => Err(crate::DbError::InvalidData(format!(
                "unknown download status: {other}"
            ))),
        }
    }
}

/// A download record. Only authorized sources are ever downloaded; the
/// record itself is just bookkeeping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    /// Stable download identity.
    pub id: Uuid,
    /// Profile that requested it, if any.
    pub profile_id: Option<Uuid>,
    /// Media being downloaded.
    pub media_id: MediaId,
    /// Authorized source URL being fetched.
    pub source_url: String,
    /// Destination path on disk, once known.
    pub local_path: Option<String>,
    /// Current state.
    pub status: DownloadStatus,
    /// Total size in bytes, if the server reported it.
    pub bytes_total: Option<i64>,
    /// Bytes fetched so far.
    pub bytes_downloaded: i64,
    /// Unix seconds when created.
    pub created_at: i64,
    /// Unix seconds of the last change.
    pub updated_at: i64,
}

/// A stored smart collection: a name plus a versioned rule set,
/// evaluated at read time over the owning profile's library (see
/// `lighthouse_core::smart`). Membership is never stored.
#[derive(Debug, Clone, PartialEq)]
pub struct SmartCollection {
    /// Stable collection identity.
    pub id: Uuid,
    /// Owning profile; rules evaluate against this profile only.
    pub profile_id: Uuid,
    /// Display name, unique per profile (enforced by the database).
    pub name: String,
    /// The rule set defining membership.
    pub rules: SmartCollectionRules,
    /// Unix seconds when created.
    pub created_at: i64,
    /// Unix seconds of the last rename / rule edit.
    pub updated_at: i64,
}

/// Keyset cursor for `Database::list_playback_progress_page`:
/// the sort key of the last row scanned, in the page order
/// (`updated_at` descending, then provider / external id /
/// episode key ascending). Opaque to callers — pass
/// `PlaybackProgressPage::next_cursor` back unchanged. It is
/// serializable so a UI can stash it across frames.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackProgressCursor {
    /// `updated_at` of the last scanned row.
    pub updated_at: i64,
    /// Provider of the last scanned row.
    pub provider: String,
    /// External id of the last scanned row.
    pub external_id: String,
    /// Episode key (`''` movie/series-level, `'s01e02'` episode)
    /// of the last scanned row.
    pub episode_key: String,
}

/// One page of playback progress, newest first.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackProgressPage {
    /// Entries in page order. May hold fewer than the requested
    /// limit when corrupt rows were skipped (see
    /// `skipped_corrupt`) or the set is exhausted.
    pub entries: Vec<PlaybackProgressEntry>,
    /// Cursor for the next page, or `None` when the set is
    /// exhausted. Based on the last *scanned* row, so skipped
    /// corrupt rows are never rescanned or able to stall paging.
    pub next_cursor: Option<PlaybackProgressCursor>,
    /// Rows skipped by corrupt-row isolation in this page
    /// (unparseable kind/progress values); each is logged.
    pub skipped_corrupt: usize,
}

/// Row counts removed by `Database::clear_history`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClearHistoryReport {
    /// Watch-history rows deleted.
    pub watch_history: usize,
    /// Playback-progress rows deleted.
    pub playback_progress: usize,
    /// Continue-watching dismissal tombstones deleted.
    pub dismissals: usize,
}

/// Outcome of a successful `Database::restore_from`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    /// Snapshot of the database as it was immediately before the
    /// restore, kept next to the database file so the restore can
    /// itself be undone. `None` for an in-memory database (its
    /// rollback snapshot is temporary and removed on success).
    /// Snapshots are never pruned automatically.
    pub pre_restore_snapshot: Option<std::path::PathBuf>,
    /// Schema version of the restored backup before any migration
    /// to the current version.
    pub restored_schema_version: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_extension_debug_never_prints_token_urls_or_manifest_json() {
        // C5: manifest/transport URLs carry config tokens and the raw
        // manifest JSON may embed them; derived Debug printed all
        // three verbatim.
        let mut ext = InstalledExtension::new("org.example.meta", "Example Meta", "1.0.0", 42);
        ext.manifest_url =
            Some("https://addons.example.org/SECRETTOKEN123/manifest.json".to_owned());
        ext.transport_url = Some("https://addons.example.org/SECRETTOKEN123".to_owned());
        ext.manifest_json =
            Some(r#"{"id":"org.example.meta","token":"SECRETTOKEN123"}"#.to_owned());
        let debug = format!("{ext:?}");
        assert!(!debug.contains("SECRETTOKEN123"), "{debug}");
        assert!(!debug.contains("addons.example.org"), "{debug}");
        // Public identity fields stay for diagnosis.
        assert!(debug.contains("org.example.meta"), "{debug}");
        assert!(debug.contains("Example Meta"), "{debug}");
        // Serialize is the persistence path and must round-trip the
        // record intact (it is not a display format; see the type
        // docs).
        let json = serde_json::to_string(&ext).unwrap();
        let back: InstalledExtension = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ext);
    }
}
