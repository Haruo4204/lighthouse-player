//! Repository methods on [`Database`].
//!
//! Plain inherent methods, grouped by aggregate. All timestamps are Unix
//! seconds supplied by the caller. Methods returning `bool` report whether
//! a row was actually inserted/changed/removed, so idempotent operations
//! (re-adding a favorite, removing a missing item) are not errors — but
//! referential mistakes (favorite for a nonexistent media item) still are,
//! via SQLite foreign-key enforcement.

use std::collections::HashSet;
use std::str::FromStr;

use lighthouse_core::{
    ensure_name_available, episode_key, normalize_collection_description,
    normalize_collection_name, Collection, CollectionError, Episode, MediaId, MediaIdentity,
    MediaItem, MediaKind, Profile, Season, ValidationError, WatchProgress,
    FINISHED_REMAINING_FRACTION, FINISHED_THRESHOLD_MAX_SECS, FINISHED_THRESHOLD_MIN_FRACTION,
    FINISHED_THRESHOLD_MIN_SECS, MAX_COLLECTION_ITEMS, MAX_EXPORT_COLLECTIONS,
    MIN_RESUME_POSITION_SECS,
};
use rusqlite::{params, OptionalExtension, Params, Row};
use uuid::Uuid;

use crate::models::{
    ClearHistoryReport, ContinueWatchingDismissal, ContinueWatchingItem, Download, DownloadStatus,
    ExtensionErrorKind, ExtensionHealth, InstalledExtension, PlaybackProgressCursor,
    PlaybackProgressEntry, PlaybackProgressPage,
};
use crate::{Database, DbError, PlaybackRecord, Result};

/// Column list matching [`media_from_row`]'s expected indices, unprefixed.
const MEDIA_COLUMNS: &str = "provider, external_id, kind, title, year, genres_json, \
                             poster_url, backdrop_url, description, rating";

/// Byte budget for `cached_metadata` (64 MiB). Enforced at startup
/// via [`Database::purge_cache_to_byte_limit`] and amortized during
/// the session by [`Database::put_cached_metadata`] (T15-2); it is a
/// bound on stored key+payload bytes, not on the database file, whose
/// freed pages are reused by later cache writes.
pub const CACHED_METADATA_MAX_BYTES: i64 = 64 * 1024 * 1024;

/// Amortized-purge interval for `cached_metadata` (T15-2): after
/// this many key+payload bytes have been written through one
/// [`Database`] handle, the next put also runs the (full-table
/// window-scan) bound purge, so a long session cannot grow the
/// cache unboundedly past [`CACHED_METADATA_MAX_BYTES`] between
/// restarts. 8 MiB keeps the purge cost (~0.1 s at 10k rows,
/// measured Team 15) rare relative to bytes written while bounding
/// overshoot to one interval per handle.
pub const CACHED_METADATA_PURGE_INTERVAL_BYTES: i64 = 8 * 1024 * 1024;

/// Hard cap on one [`Database::list_playback_progress_page`] page,
/// so no caller can accidentally re-create the unbounded
/// `list_all_playback_progress` scan (~72 ms at 10k rows) through
/// the paginated API. Larger limits are clamped to this.
pub const PLAYBACK_PROGRESS_PAGE_MAX: usize = 1_000;

/// How far (seconds) playback must advance beyond the position
/// snapshot taken at dismissal before a dismissed continue-watching
/// card resurfaces on its own.
const DISMISSAL_RESURFACE_ADVANCE_SECS: f64 = 60.0;

/// Where one title's stored metadata came from (schema v6, P-1).
///
/// The addon variants always carry an addon id and the non-addon
/// variants never do; [`Database::upsert_media_provenance`] enforces
/// that pairing, as does the table's CHECK constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaProvenanceSourceKind {
    /// An addon catalog/search response supplied the metadata.
    AddonCatalog,
    /// An addon meta/details response supplied the metadata.
    AddonMeta,
    /// The local library scan supplied the metadata.
    LocalLibrary,
    /// The user supplied or corrected the metadata by hand.
    Manual,
}

impl MediaProvenanceSourceKind {
    /// Stable lowercase identifier, as stored in the database.
    pub fn as_str(self) -> &'static str {
        match self {
            MediaProvenanceSourceKind::AddonCatalog => "addon_catalog",
            MediaProvenanceSourceKind::AddonMeta => "addon_meta",
            MediaProvenanceSourceKind::LocalLibrary => "local_library",
            MediaProvenanceSourceKind::Manual => "manual",
        }
    }

    /// Whether this source is an addon (and so must name one).
    pub fn is_addon(self) -> bool {
        matches!(
            self,
            MediaProvenanceSourceKind::AddonCatalog | MediaProvenanceSourceKind::AddonMeta
        )
    }

    pub(crate) fn from_db(s: &str) -> Result<Self> {
        match s {
            "addon_catalog" => Ok(MediaProvenanceSourceKind::AddonCatalog),
            "addon_meta" => Ok(MediaProvenanceSourceKind::AddonMeta),
            "local_library" => Ok(MediaProvenanceSourceKind::LocalLibrary),
            "manual" => Ok(MediaProvenanceSourceKind::Manual),
            other => Err(DbError::InvalidData(format!(
                "unknown media provenance source kind: {other}"
            ))),
        }
    }
}

/// One persisted attribution row: `source_kind` (from `addon_id`,
/// for addon sources) supplied metadata for `media_id`, last
/// recorded/confirmed at `updated_at`.
///
/// `locked` is the pinned-source flag (fix-match / locked
/// override, P-2): at most one row per title is locked, and it
/// changes only through [`Database::lock_media_provenance`] /
/// [`Database::unlock_media_provenance`] — upserting attribution
/// never sets or clears it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaProvenance {
    /// Title this attribution is for (the library key).
    pub media_id: MediaId,
    /// Addon that supplied the metadata; `Some` exactly for the
    /// addon source kinds, `None` for local/manual.
    pub addon_id: Option<String>,
    /// Kind of source that supplied the metadata.
    pub source_kind: MediaProvenanceSourceKind,
    /// Whether this is the title's single pinned source.
    pub locked: bool,
    /// Unix seconds when this attribution was last
    /// recorded/confirmed (the freshness input).
    pub updated_at: i64,
}

/// Column list matching [`provenance_from_row`]'s expected indices.
const PROVENANCE_COLUMNS: &str = "provider, external_id, addon_id, source_kind, locked, updated_at";

/// Validates the addon-id/source-kind pairing and returns the
/// stored `addon_id` column value (`''` for non-addon sources, so
/// the primary key bites). Rejects rather than coercing: an addon
/// attribution without an addon, or a manual/local one inventing
/// an addon, is a caller bug, and silently rewriting it would
/// falsify the attribution this table exists to preserve.
fn provenance_addon_column(
    addon_id: Option<&str>,
    source_kind: MediaProvenanceSourceKind,
) -> Result<&str> {
    match (source_kind.is_addon(), addon_id) {
        (true, Some(id)) if !id.is_empty() && id.trim() == id => Ok(id),
        (false, None) => Ok(""),
        _ => Err(DbError::InvalidData(format!(
            "media provenance source {} {} an addon id",
            source_kind.as_str(),
            if source_kind.is_addon() {
                "requires"
            } else {
                "must not carry"
            }
        ))),
    }
}

fn provenance_from_row(row: &Row<'_>) -> Result<MediaProvenance> {
    let addon_id: String = row.get(2)?;
    let source_kind = MediaProvenanceSourceKind::from_db(&row.get::<_, String>(3)?)?;
    let addon_id = (!addon_id.is_empty()).then_some(addon_id);
    if source_kind.is_addon() != addon_id.is_some() {
        return Err(DbError::InvalidData(format!(
            "media provenance source {} with {} addon id",
            source_kind.as_str(),
            if addon_id.is_some() { "an" } else { "no" }
        )));
    }
    let locked = match row.get::<_, i64>(4)? {
        0 => false,
        1 => true,
        other => {
            return Err(DbError::InvalidData(format!(
                "media provenance locked flag is {other}, not 0/1"
            )))
        }
    };
    Ok(MediaProvenance {
        media_id: MediaId {
            provider: row.get(0)?,
            external_id: row.get(1)?,
        },
        addon_id,
        source_kind,
        locked,
        updated_at: row.get(5)?,
    })
}

/// The continue-watching query. Parameters: profile id, finished
/// remaining fraction, finished threshold floor cap (s), finished
/// threshold floor fraction, finished threshold ceiling (s), limit,
/// dismissal resurface advance (s), offset (corrupt-row batching in
/// [`Database::continue_watching`]).
/// The finished filter is the core clamp in SQL form — unfinished
/// iff `duration - position > clamp(fraction * duration,
/// min(floor cap, floor fraction * duration), ceiling)` (LIB-3:
/// the floor is proportional, so a flat 30 s floor cannot swallow
/// a short item) — with the constants bound from `lighthouse-core`, so
/// SQL and [`WatchProgress::is_finished`] cannot drift. (`MAX`/`MIN`
/// with multiple arguments are SQLite's scalar clamp; both columns
/// are `NOT NULL` and in the covering index, so the plan is
/// unchanged.) Kept as a constant so tests can assert its query
/// plan against the exact SQL production runs.
const CONTINUE_WATCHING_SQL: &str = "\
    SELECT m.provider, m.external_id, m.kind, m.title, m.year, \
           m.genres_json, m.poster_url, m.backdrop_url, \
           m.description, m.rating, \
           p.season_number, p.episode_number, p.position_secs, \
           p.duration_secs, p.updated_at \
    FROM playback_progress p \
    JOIN media_items m \
      ON m.provider = p.provider AND m.external_id = p.external_id \
    WHERE p.profile_id = ?1 \
      AND p.position_secs > 0 \
      AND p.duration_secs > 0 \
      AND p.duration_secs - p.position_secs > \
          MAX(MIN(?3, p.duration_secs * ?4), \
              MIN(?5, p.duration_secs * ?2)) \
      AND NOT EXISTS ( \
          SELECT 1 FROM continue_watching_dismissals d \
          WHERE d.profile_id = p.profile_id \
            AND d.provider = p.provider \
            AND d.external_id = p.external_id \
            AND d.episode_key = p.episode_key \
            AND p.position_secs >= d.position_secs \
            AND p.position_secs < d.position_secs + ?7 \
      ) \
    ORDER BY p.updated_at DESC, p.provider, p.external_id, p.episode_key \
    LIMIT ?6 OFFSET ?8";

/// The list-all-progress query: same join/columns/order as
/// continue-watching, without its unfinished/dismissal filters.
/// Parameter: profile id. The `playback_progress` side is served
/// entirely by the `idx_playback_progress_cw` covering index
/// (profile, updated_at order, tie-break, and payload columns);
/// `media_items` is a primary-key lookup per row.
const LIST_ALL_PLAYBACK_PROGRESS_SQL: &str = "\
    SELECT m.provider, m.external_id, m.kind, m.title, m.year, \
           m.genres_json, m.poster_url, m.backdrop_url, \
           m.description, m.rating, \
           p.season_number, p.episode_number, p.position_secs, \
           p.duration_secs, p.updated_at, p.episode_key \
    FROM playback_progress p \
    JOIN media_items m \
      ON m.provider = p.provider AND m.external_id = p.external_id \
    WHERE p.profile_id = ?1 \
    ORDER BY p.updated_at DESC, p.provider, p.external_id, p.episode_key";

/// First page of the paginated progress query. Parameters:
/// profile id, limit (page size + 1, to detect a next page).
const PLAYBACK_PROGRESS_PAGE_SQL: &str = "\
    SELECT m.provider, m.external_id, m.kind, m.title, m.year, \
           m.genres_json, m.poster_url, m.backdrop_url, \
           m.description, m.rating, \
           p.season_number, p.episode_number, p.position_secs, \
           p.duration_secs, p.updated_at, p.episode_key \
    FROM playback_progress p \
    JOIN media_items m \
      ON m.provider = p.provider AND m.external_id = p.external_id \
    WHERE p.profile_id = ?1 \
    ORDER BY p.updated_at DESC, p.provider, p.external_id, p.episode_key \
    LIMIT ?2";

/// Keyset continuation of the paginated progress query: rows
/// strictly after the cursor in page order (`updated_at` DESC,
/// then provider/external_id/episode_key ASC). Keyset, not
/// OFFSET: page cost is O(page size) at any depth and rows
/// inserted/updated between pages cannot shift the window into
/// duplicates or skips of unchanged rows. Parameters: profile id,
/// cursor updated_at/provider/external_id/episode_key, limit.
/// The predicate matches the `idx_playback_progress_cw` column
/// order, so the planner seeks straight to the cursor.
const PLAYBACK_PROGRESS_PAGE_AFTER_SQL: &str = "\
    SELECT m.provider, m.external_id, m.kind, m.title, m.year, \
           m.genres_json, m.poster_url, m.backdrop_url, \
           m.description, m.rating, \
           p.season_number, p.episode_number, p.position_secs, \
           p.duration_secs, p.updated_at, p.episode_key \
    FROM playback_progress p \
    JOIN media_items m \
      ON m.provider = p.provider AND m.external_id = p.external_id \
    WHERE p.profile_id = ?1 \
      AND (p.updated_at < ?2 \
           OR (p.updated_at = ?2 AND p.provider > ?3) \
           OR (p.updated_at = ?2 AND p.provider = ?3 \
               AND p.external_id > ?4) \
           OR (p.updated_at = ?2 AND p.provider = ?3 \
               AND p.external_id = ?4 AND p.episode_key > ?5)) \
    ORDER BY p.updated_at DESC, p.provider, p.external_id, p.episode_key \
    LIMIT ?6";

/// Byte cap on a stored raw manifest. Mirrors the addon transport's
/// response ceiling (4 MiB) without depending on `lighthouse-addon`:
/// the DB must never become permanent bulk for a manifest no fetch
/// could legitimately have produced.
pub const EXTENSION_MANIFEST_JSON_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Byte cap on one serialized per-extension setting value.
pub const EXTENSION_SETTING_VALUE_MAX_BYTES: usize = 64 * 1024;
/// Saturation cap for [`ExtensionHealth::consecutive_failures`]
/// (mirrors the schema v7 CHECK).
pub const EXTENSION_HEALTH_MAX_CONSECUTIVE_FAILURES: i64 = 1_000_000;

// Install-record field caps mirroring `lighthouse-addon` manifest
// validation, duplicated as literals so the DB layer stays free of
// a transport dependency. If the addon caps ever widen, widen here.
const EXTENSION_ID_MAX_CHARS: usize = 256;
const EXTENSION_NAME_MAX_CHARS: usize = 512;
const EXTENSION_VERSION_MAX_CHARS: usize = 128;
const EXTENSION_URL_MAX_CHARS: usize = 8_192;
const EXTENSION_SETTING_KEY_MAX_CHARS: usize = 128;

/// Character hygiene shared by extension text fields: control and
/// bidi-override characters corrupt logs/UI and can spoof names
/// (same rule as manifest validation in `lighthouse-addon`).
fn extension_text_is_clean(value: &str) -> bool {
    !value.chars().any(|c| {
        c.is_control()
            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' | '\u{feff}')
    })
}

fn validate_extension_text(field: &str, value: &str, max_chars: usize) -> Result<()> {
    if value.trim().is_empty() {
        return Err(DbError::InvalidData(format!(
            "extension {field} must not be empty"
        )));
    }
    if value.chars().count() > max_chars {
        return Err(DbError::InvalidData(format!(
            "extension {field} exceeds {max_chars} characters"
        )));
    }
    if !extension_text_is_clean(value) {
        return Err(DbError::InvalidData(format!(
            "extension {field} contains control or bidi-override characters"
        )));
    }
    Ok(())
}

fn validate_extension_id(id: &str) -> Result<()> {
    validate_extension_text("id", id, EXTENSION_ID_MAX_CHARS)
}

fn validate_extension_timestamp(field: &str, value: i64) -> Result<()> {
    if value < 0 {
        return Err(DbError::InvalidData(format!(
            "extension {field} must not be negative"
        )));
    }
    Ok(())
}

/// Domain validation for an install record at the DB boundary
/// (Team 14): the service layer validates the fetched manifest,
/// but this is the last gate before persistence, and direct
/// callers (tests, future importers, a corrupt settings restore)
/// must not be able to store an empty-id, oversized, or
/// log-spoofing record that every later list/query then trips
/// over. Deliberately *not* checked here: URL shape/egress and
/// manifest JSON parseability — those need the addon crate's
/// trust classes, and legacy/corrupt stored manifests must stay
/// representable so refresh can fail closed on them. Only size
/// is capped. Error messages name fields, never values (URLs and
/// manifest JSON may carry config tokens).
fn validate_installed_extension(extension: &InstalledExtension) -> Result<()> {
    validate_extension_id(&extension.id)?;
    validate_extension_text("name", &extension.name, EXTENSION_NAME_MAX_CHARS)?;
    validate_extension_text("version", &extension.version, EXTENSION_VERSION_MAX_CHARS)?;
    for (field, url) in [
        ("manifest_url", &extension.manifest_url),
        ("transport_url", &extension.transport_url),
    ] {
        if let Some(url) = url {
            validate_extension_text(field, url, EXTENSION_URL_MAX_CHARS)?;
        }
    }
    if let Some(manifest_json) = &extension.manifest_json {
        if manifest_json.len() > EXTENSION_MANIFEST_JSON_MAX_BYTES {
            return Err(DbError::InvalidData(format!(
                "extension manifest_json exceeds {EXTENSION_MANIFEST_JSON_MAX_BYTES} bytes"
            )));
        }
    }
    validate_extension_timestamp("installed_at", extension.installed_at)?;
    validate_extension_timestamp("updated_at", extension.updated_at)?;
    Ok(())
}

const EXTENSION_COLUMNS: &str = "id, name, version, manifest_url, transport_url, \
                                 manifest_json, enabled, installed_at, updated_at";

fn extension_from_row(row: &Row<'_>) -> Result<InstalledExtension> {
    Ok(InstalledExtension {
        id: row.get(0)?,
        name: row.get(1)?,
        version: row.get(2)?,
        manifest_url: row.get(3)?,
        transport_url: row.get(4)?,
        manifest_json: row.get(5)?,
        enabled: row.get::<_, i64>(6)? != 0,
        installed_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn extension_health_from_row(row: &Row<'_>) -> Result<ExtensionHealth> {
    let last_error_kind =
        match row.get::<_, Option<String>>(5)? {
            None => None,
            Some(raw) => Some(ExtensionErrorKind::from_stored(&raw).ok_or_else(|| {
                DbError::InvalidData("unknown extension health error kind".into())
            })?),
        };
    Ok(ExtensionHealth {
        extension_id: row.get(0)?,
        last_checked_at: row.get(1)?,
        last_success_at: row.get(2)?,
        last_failure_at: row.get(3)?,
        consecutive_failures: row.get(4)?,
        last_error_kind,
    })
}

/// Escape a literal for use inside a `LIKE … ESCAPE '\'` pattern, so an
/// addon id containing `%`, `_`, or `\` cannot widen the match.
fn escape_like(literal: &str) -> String {
    let mut out = String::with_capacity(literal.len());
    for ch in literal.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub(crate) fn parse_uuid(value: &str) -> Result<Uuid> {
    Uuid::parse_str(value)
        .map_err(|_| DbError::InvalidData(format!("bad uuid in database: {value}")))
}

/// Reads a [`MediaItem`] from columns `offset..offset + 10`, in
/// [`MEDIA_COLUMNS`] order.
pub(crate) fn media_from_row(row: &Row<'_>, offset: usize) -> Result<MediaItem> {
    let kind_raw: String = row.get(offset + 2)?;
    let genres_json: String = row.get(offset + 5)?;
    // Corrupt-row isolation: unreadable genres degrade to none
    // (same rule as statistics) instead of failing every list
    // this item appears in. Identity/title/kind stay strict.
    let genres: Vec<String> = serde_json::from_str(&genres_json).unwrap_or_else(|err| {
        tracing::warn!(%err, "corrupt genres_json; treating as no genres");
        Vec::new()
    });
    Ok(MediaItem {
        id: MediaId {
            provider: row.get(offset)?,
            external_id: row.get(offset + 1)?,
        },
        kind: MediaKind::from_str(&kind_raw)
            .map_err(|_| DbError::InvalidData(format!("unknown media kind: {kind_raw}")))?,
        title: row.get(offset + 3)?,
        year: row.get(offset + 4)?,
        genres,
        poster_url: row.get(offset + 6)?,
        backdrop_url: row.get(offset + 7)?,
        description: row.get(offset + 8)?,
        rating: row.get(offset + 9)?,
    })
}

fn episode_pair(season: Option<u32>, episode: Option<u32>) -> Option<(u32, u32)> {
    match (season, episode) {
        (Some(s), Some(e)) => Some((s, e)),
        _ => None,
    }
}

/// `(media, episode, progress, updated_at)` — the shared
/// continue-watching / list-all-progress row shape.
type ProgressRowParts = (MediaItem, Option<(u32, u32)>, WatchProgress, i64);

/// Reads [`ProgressRowParts`]: media columns `0..10`, then season,
/// episode, position, duration, updated_at.
fn progress_row_parts(row: &Row<'_>) -> Result<ProgressRowParts> {
    let position_secs: f64 = row.get(12)?;
    let duration_secs: f64 = row.get(13)?;
    // Corrupt-row isolation: negative/non-finite progress is not a
    // resumable position; list callers skip such rows (logged)
    // instead of failing the whole list. Overshoot past a known
    // duration clamps, exactly as WatchProgress::new does.
    if !position_secs.is_finite()
        || !duration_secs.is_finite()
        || position_secs < 0.0
        || duration_secs < 0.0
    {
        return Err(DbError::InvalidData(format!(
            "corrupt playback progress: position {position_secs}, duration {duration_secs}"
        )));
    }
    let position_secs = if duration_secs > 0.0 {
        position_secs.min(duration_secs)
    } else {
        position_secs
    };
    Ok((
        media_from_row(row, 0)?,
        episode_pair(row.get(10)?, row.get(11)?),
        WatchProgress {
            position_secs,
            duration_secs,
        },
        row.get(14)?,
    ))
}

/// Cursor for a scanned progress row (columns as in
/// [`progress_row_parts`], plus episode_key at 15). Read from raw
/// columns so even a corrupt row advances pagination — including
/// wrong-typed cursor columns (DB-8): a text/blob `updated_at`
/// sorts above every integer in the page order, so `i64::MAX`
/// as its cursor excludes it from the next page while keeping
/// every integer row reachable, and text columns degrade to
/// their lossy rendering. Infallible by design: pagination must
/// never get stuck behind one corrupt row.
fn progress_cursor(row: &Row<'_>) -> PlaybackProgressCursor {
    use rusqlite::types::Value;
    fn text(row: &Row<'_>, index: usize) -> String {
        match row.get::<_, Value>(index) {
            Ok(Value::Text(value)) => value,
            Ok(Value::Blob(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
            Ok(Value::Integer(value)) => value.to_string(),
            Ok(Value::Real(value)) => value.to_string(),
            _ => String::new(),
        }
    }
    let updated_at = match row.get::<_, Value>(14) {
        Ok(Value::Integer(value)) => value,
        Ok(Value::Real(value)) => value as i64,
        Ok(Value::Text(value)) => value.parse().unwrap_or(i64::MAX),
        _ => i64::MAX,
    };
    PlaybackProgressCursor {
        updated_at,
        provider: text(row, 0),
        external_id: text(row, 1),
        episode_key: text(row, 15),
    }
}

/// Inverse of `lighthouse_core::episode_key`: `''` is the movie/series-level
/// row, `'s01e02'` is `(1, 2)`.
fn parse_episode_key(key: &str) -> Result<Option<(u32, u32)>> {
    if key.is_empty() {
        return Ok(None);
    }
    let parsed = key
        .strip_prefix('s')
        .and_then(|rest| rest.split_once('e'))
        .and_then(|(season, episode)| {
            Some((season.parse::<u32>().ok()?, episode.parse::<u32>().ok()?))
        });
    match parsed {
        Some(pair) => Ok(Some(pair)),
        None => Err(DbError::InvalidData(format!(
            "bad episode_key in database: {key}"
        ))),
    }
}

fn dismissal_episode_key(episode: Option<(u32, u32)>) -> String {
    match episode {
        Some((season, episode)) => episode_key(season, episode),
        None => String::new(),
    }
}

/// Most manual collections one profile may hold. Mirrors the
/// smart-collection cap (STAT-3): aligned with the export bound,
/// since a profile past this could not be exported whole, and an
/// unbounded list is render cost with no user value.
const MAX_MANUAL_COLLECTIONS_PER_PROFILE: usize = MAX_EXPORT_COLLECTIONS;

/// Maps a core collection-invariant failure onto the typed DB
/// validation error, preserving the human-readable reason (the
/// app surfaces `Display` in its status banner). Mirror of the
/// smart-collection mapping in `smart_collections.rs`.
fn manual_collection_error(err: CollectionError) -> DbError {
    match err {
        CollectionError::Validation(err) => err.into(),
        CollectionError::NameTaken { name } => ValidationError::OutOfRange {
            field: "collection name",
            value: format!("{name:?} already exists in this profile"),
        }
        .into(),
        CollectionError::TooManyItems => ValidationError::OutOfRange {
            field: "collection items",
            value: format!("already holds the maximum of {MAX_COLLECTION_ITEMS} items"),
        }
        .into(),
        other => ValidationError::OutOfRange {
            field: "collection",
            value: other.to_string(),
        }
        .into(),
    }
}

fn manual_name_taken(name: &str) -> DbError {
    manual_collection_error(CollectionError::NameTaken {
        name: name.to_owned(),
    })
}

/// Backstop for the check-then-write name check: if another
/// connection wins the race, the UNIQUE constraint still surfaces
/// as the typed name-taken error, not raw SQLite text.
fn map_manual_write_error(err: rusqlite::Error, canonical_name: &str) -> DbError {
    if let rusqlite::Error::SqliteFailure(failure, _) = &err {
        if failure.code == rusqlite::ErrorCode::ConstraintViolation {
            return manual_name_taken(canonical_name);
        }
    }
    err.into()
}

/// Maps a `collection_items` insert failure: after the caller's
/// duplicate/existence checks, a constraint failure is the
/// media-item foreign key, surfaced typed instead of raw.
fn map_collection_item_write_error(err: rusqlite::Error, media_id: &MediaId) -> DbError {
    if let rusqlite::Error::SqliteFailure(failure, _) = &err {
        if failure.code == rusqlite::ErrorCode::ConstraintViolation {
            return ValidationError::OutOfRange {
                field: "collection items",
                value: format!("no such media item: {media_id}"),
            }
            .into();
        }
    }
    err.into()
}

/// Bidi embeddings/overrides and isolates can make a stored name
/// render as a different name in every list, and the purely
/// invisible ZWSP/BOM make distinct names look identical. Reject
/// them here on the write path, before canonicalization. The set
/// is identical to core's narrowed ban (I-10, 980c09e) so manual
/// and smart collections accept exactly the same names: ZWNJ/ZWJ
/// (meaning-bearing in Persian/Arabic-script spelling), the bidi
/// marks ALM/LRM/RLM (punctuation placement in mixed-direction
/// names), and the word joiner all pass verbatim.
fn reject_bidi_formatting_in_collection_name(name: &str) -> Result<()> {
    let bad = name.chars().any(|c| {
        matches!(c, '\u{200b}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
    });
    if bad {
        return Err(ValidationError::OutOfRange {
            field: "collection name",
            value: "contains bidirectional override/isolate or zero-width characters".to_owned(),
        }
        .into());
    }
    Ok(())
}

/// Canonicalizes and strict-validates a proposed manual-collection
/// write: canonical name (availability is checked against the DB
/// by the caller) and canonical description. With `check_items`
/// (create), membership must also be an ordered set within
/// [`MAX_COLLECTION_ITEMS`]; the cap is checked before the
/// duplicate scan so a hostile item list costs bounded work.
/// Update passes `false`: it never writes items, and renaming a
/// legacy over-cap collection must stay possible. Returns the
/// name and description as they will be stored.
fn prepare_manual_collection_write(
    collection: &Collection,
    check_items: bool,
) -> Result<(String, Option<String>)> {
    reject_bidi_formatting_in_collection_name(&collection.name)?;
    let canonical_name = normalize_collection_name(&collection.name)?;
    let description = normalize_collection_description(collection.description.as_deref())?;
    if check_items {
        if collection.item_ids.len() > MAX_COLLECTION_ITEMS {
            return Err(manual_collection_error(CollectionError::TooManyItems));
        }
        let mut seen = HashSet::with_capacity(collection.item_ids.len());
        for item_id in &collection.item_ids {
            item_id.validate()?;
            if !seen.insert(item_id) {
                return Err(ValidationError::OutOfRange {
                    field: "collection items",
                    value: format!("duplicate item: {item_id}"),
                }
                .into());
            }
        }
    }
    Ok((canonical_name, description))
}

impl Database {
    // ---- Profiles -----------------------------------------------------

    /// Inserts a new profile. Errors if the id already exists.
    pub fn create_profile(&self, profile: &Profile, now: i64) -> Result<()> {
        profile.validate()?;
        self.conn.execute(
            "INSERT INTO profiles (id, name, avatar_url, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?4)",
            params![
                profile.id.to_string(),
                profile.name,
                profile.avatar_url,
                now
            ],
        )?;
        Ok(())
    }

    /// Fetches one profile by id.
    pub fn get_profile(&self, id: Uuid) -> Result<Option<Profile>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, avatar_url FROM profiles WHERE id = ?1")?;
        let row = stmt
            .query_row(params![id.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .optional()?;
        match row {
            Some((id, name, avatar_url)) => Ok(Some(Profile {
                id: parse_uuid(&id)?,
                name,
                avatar_url,
            })),
            None => Ok(None),
        }
    }

    /// Lists all profiles, oldest first.
    pub fn list_profiles(&self) -> Result<Vec<Profile>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, avatar_url FROM profiles ORDER BY created_at, name")?;
        let mut rows = stmt.query([])?;
        let mut profiles = Vec::new();
        while let Some(row) = rows.next()? {
            // Corrupt-row isolation: one bad uuid — or one
            // wrong-typed column (DB-8) — must not hide every
            // profile. The whole row parse is inside the
            // isolation boundary.
            let parsed = (|| -> Result<Profile> {
                Ok(Profile {
                    id: parse_uuid(&row.get::<_, String>(0)?)?,
                    name: row.get(1)?,
                    avatar_url: row.get(2)?,
                })
            })();
            match parsed {
                Ok(profile) => profiles.push(profile),
                Err(err) => tracing::warn!(%err, "skipping corrupt profile row"),
            }
        }
        Ok(profiles)
    }

    /// Deletes a profile and, via cascade, its favorites, progress,
    /// collections, and history. Returns `true` if a profile was removed.
    pub fn delete_profile(&self, id: Uuid) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM profiles WHERE id = ?1",
            params![id.to_string()],
        )?;
        Ok(changed > 0)
    }

    // ---- Media items, seasons, episodes -------------------------------

    /// Inserts or updates a media item (keyed by provider + external id).
    /// `created_at` is preserved on update; `updated_at` becomes `now`.
    pub fn upsert_media_item(&self, item: &MediaItem, now: i64) -> Result<()> {
        item.validate()?;
        let genres_json = serde_json::to_string(&item.genres)?;
        self.conn.execute(
            "INSERT INTO media_items (provider, external_id, kind, title, year, \
                 genres_json, poster_url, backdrop_url, description, rating, \
                 created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11) \
             ON CONFLICT (provider, external_id) DO UPDATE SET \
                 kind = excluded.kind, title = excluded.title, \
                 year = excluded.year, genres_json = excluded.genres_json, \
                 poster_url = excluded.poster_url, \
                 backdrop_url = excluded.backdrop_url, \
                 description = excluded.description, rating = excluded.rating, \
                 updated_at = excluded.updated_at",
            params![
                item.id.provider,
                item.id.external_id,
                item.kind.as_str(),
                item.title,
                item.year,
                genres_json,
                item.poster_url,
                item.backdrop_url,
                item.description,
                item.rating,
                now,
            ],
        )?;
        Ok(())
    }

    /// Inserts or updates a metadata response under the ID it was
    /// *requested* with — the ID-alias rule (see
    /// [`MediaIdentity`]): the requested ID is the library key, and
    /// a differing ID claimed by the response (`item.id`) is an
    /// alias, never a key.
    ///
    /// The item is canonicalized to `requested_id` before upsert,
    /// so favorites, playback progress, collections, and dismissals
    /// already keyed by the requested ID stay attached, and a
    /// re-fetch whose alias differs again updates the same row
    /// instead of creating a second, orphaned one. The alias itself
    /// is not persisted (no table for it yet — existing tables
    /// suffice for library stability; see
    /// `docs/DATABASE_SCHEMA.md` for the future alias-table design
    /// if lookup-by-alias ever ships). The returned
    /// [`MediaIdentity`] carries the alias for caller diagnostics.
    ///
    /// Callers must use this — not [`Database::upsert_media_item`]
    /// with the response's own ID — whenever the item came from a
    /// request made under a known ID.
    pub fn upsert_media_item_for_request(
        &self,
        requested_id: &MediaId,
        item: &MediaItem,
        now: i64,
    ) -> Result<MediaIdentity> {
        let identity = MediaIdentity::new(requested_id.clone(), Some(item.id.clone()));
        identity.validate()?;
        self.upsert_media_item(&identity.canonical_item(item), now)?;
        Ok(identity)
    }

    /// Fetches one media item by id.
    pub fn get_media_item(&self, id: &MediaId) -> Result<Option<MediaItem>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {MEDIA_COLUMNS} FROM media_items \
             WHERE provider = ?1 AND external_id = ?2"
        ))?;
        let mut rows = stmt.query(params![id.provider, id.external_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(media_from_row(row, 0)?)),
            None => Ok(None),
        }
    }

    /// Deletes a media item and everything referencing it (cascade).
    pub fn delete_media_item(&self, id: &MediaId) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM media_items WHERE provider = ?1 AND external_id = ?2",
            params![id.provider, id.external_id],
        )?;
        Ok(changed > 0)
    }

    /// Inserts or updates a season. The series must already exist.
    pub fn upsert_season(&self, season: &Season) -> Result<()> {
        season.validate()?;
        self.conn.execute(
            "INSERT INTO seasons (provider, external_id, number, title, poster_url) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT (provider, external_id, number) DO UPDATE SET \
                 title = excluded.title, poster_url = excluded.poster_url",
            params![
                season.series_id.provider,
                season.series_id.external_id,
                season.number,
                season.title,
                season.poster_url,
            ],
        )?;
        Ok(())
    }

    /// Lists a series' seasons in number order.
    pub fn list_seasons(&self, series_id: &MediaId) -> Result<Vec<Season>> {
        let mut stmt = self.conn.prepare(
            "SELECT number, title, poster_url FROM seasons \
             WHERE provider = ?1 AND external_id = ?2 ORDER BY number",
        )?;
        let mut rows = stmt.query(params![series_id.provider, series_id.external_id])?;
        let mut seasons = Vec::new();
        while let Some(row) = rows.next()? {
            // Corrupt-row isolation (DB-8): skip wrong-typed rows.
            let parsed = (|| -> Result<Season> {
                Ok(Season {
                    series_id: series_id.clone(),
                    number: row.get(0)?,
                    title: row.get(1)?,
                    poster_url: row.get(2)?,
                })
            })();
            match parsed {
                Ok(season) => seasons.push(season),
                Err(err) => tracing::warn!(%err, "skipping corrupt season row"),
            }
        }
        Ok(seasons)
    }

    /// Inserts or updates an episode, creating a bare season row first if
    /// needed so callers don't have to upsert seasons separately.
    pub fn upsert_episode(&self, episode: &Episode) -> Result<()> {
        episode.validate()?;
        // Composable: joins an outer Database::transaction as a
        // savepoint instead of failing on a nested BEGIN.
        self.transaction(|db| {
            db.conn.execute(
                "INSERT INTO seasons (provider, external_id, number) VALUES (?1, ?2, ?3) \
             ON CONFLICT (provider, external_id, number) DO NOTHING",
                params![
                    episode.series_id.provider,
                    episode.series_id.external_id,
                    episode.season_number,
                ],
            )?;
            db.conn.execute(
                "INSERT INTO episodes (provider, external_id, season_number, \
                 episode_number, title, description, runtime_secs, air_date, \
                 thumbnail_url) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
             ON CONFLICT (provider, external_id, season_number, episode_number) \
             DO UPDATE SET title = excluded.title, \
                 description = excluded.description, \
                 runtime_secs = excluded.runtime_secs, \
                 air_date = excluded.air_date, \
                 thumbnail_url = excluded.thumbnail_url",
                params![
                    episode.series_id.provider,
                    episode.series_id.external_id,
                    episode.season_number,
                    episode.episode_number,
                    episode.title,
                    episode.description,
                    episode.runtime_secs,
                    episode.air_date,
                    episode.thumbnail_url,
                ],
            )?;
            Ok(())
        })
    }

    /// Lists all episodes of a series, ordered by season then episode.
    pub fn list_episodes(&self, series_id: &MediaId) -> Result<Vec<Episode>> {
        let mut stmt = self.conn.prepare(
            "SELECT season_number, episode_number, title, description, \
                    runtime_secs, air_date, thumbnail_url \
             FROM episodes WHERE provider = ?1 AND external_id = ?2 \
             ORDER BY season_number, episode_number",
        )?;
        let mut rows = stmt.query(params![series_id.provider, series_id.external_id])?;
        let mut episodes = Vec::new();
        while let Some(row) = rows.next()? {
            // Corrupt-row isolation (DB-8): skip wrong-typed rows.
            let parsed = (|| -> Result<Episode> {
                Ok(Episode {
                    series_id: series_id.clone(),
                    season_number: row.get(0)?,
                    episode_number: row.get(1)?,
                    title: row.get(2)?,
                    description: row.get(3)?,
                    runtime_secs: row.get(4)?,
                    air_date: row.get(5)?,
                    thumbnail_url: row.get(6)?,
                })
            })();
            match parsed {
                Ok(episode) => episodes.push(episode),
                Err(err) => tracing::warn!(%err, "skipping corrupt episode row"),
            }
        }
        Ok(episodes)
    }

    // ---- Favorites ------------------------------------------------------

    /// Marks an item as a favorite. Returns `true` if newly added,
    /// `false` if it already was one. Errors if the profile or media
    /// item doesn't exist (foreign-key violation).
    pub fn add_favorite(&self, profile_id: Uuid, media_id: &MediaId, now: i64) -> Result<bool> {
        let changed = self.conn.execute(
            "INSERT INTO favorites (profile_id, provider, external_id, added_at) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (profile_id, provider, external_id) DO NOTHING",
            params![
                profile_id.to_string(),
                media_id.provider,
                media_id.external_id,
                now
            ],
        )?;
        Ok(changed > 0)
    }

    /// Removes a favorite. Returns `true` if one was removed.
    pub fn remove_favorite(&self, profile_id: Uuid, media_id: &MediaId) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM favorites \
             WHERE profile_id = ?1 AND provider = ?2 AND external_id = ?3",
            params![
                profile_id.to_string(),
                media_id.provider,
                media_id.external_id
            ],
        )?;
        Ok(changed > 0)
    }

    /// Whether the item is a favorite of the profile.
    pub fn is_favorite(&self, profile_id: Uuid, media_id: &MediaId) -> Result<bool> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM favorites \
                 WHERE profile_id = ?1 AND provider = ?2 AND external_id = ?3",
                params![
                    profile_id.to_string(),
                    media_id.provider,
                    media_id.external_id
                ],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// Lists a profile's favorites (full media items), newest first.
    /// Same-second ties break by media identity (not title) so the
    /// covering index supplies the order without a sort.
    pub fn list_favorites(&self, profile_id: Uuid) -> Result<Vec<MediaItem>> {
        let mut stmt = self.conn.prepare(
            "SELECT m.provider, m.external_id, m.kind, m.title, m.year, \
                    m.genres_json, m.poster_url, m.backdrop_url, \
                    m.description, m.rating \
             FROM favorites f \
             JOIN media_items m \
               ON m.provider = f.provider AND m.external_id = f.external_id \
             WHERE f.profile_id = ?1 \
             ORDER BY f.added_at DESC, f.provider, f.external_id",
        )?;
        let mut rows = stmt.query(params![profile_id.to_string()])?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            // Corrupt-row isolation: skip (logged) rather than
            // failing the whole list.
            match media_from_row(row, 0) {
                Ok(item) => items.push(item),
                Err(err) => tracing::warn!(%err, "skipping corrupt media row"),
            }
        }
        Ok(items)
    }
}

/// Existing progress at/above this many seconds is a real resume
/// point worth protecting from a regressed near-zero write (H-3).
const PROGRESS_REGRESSION_PROTECTED_SECS: f64 = 60.0;

/// Whether writing `new` over `existing` would regress resume /
/// Continue Watching in the failure shapes H-3 identified, as
/// opposed to an intentional restart/rewatch/seek-back (which
/// this layer cannot see and must not block: a restart writes a
/// position past the resume floor, a rewatch writes unfinished
/// progress over a finished row, both still apply):
///
/// - a near-zero write (below the core resume floor) over a
///   substantial in-progress resume point — the regressed
///   fallback attempt that ignored resume, played from 0, and
///   errored at a few seconds; or
/// - a finished write whose duration is shorter than the
///   existing position — a wrong/short cut clamping the resume
///   point into a fabricated finish.
///
/// The player-side monotonic floor is the primary guard; this is
/// the DB belt for writers whose floor was already lost upstream
/// (e.g. gate refusal before any load). Shared with
/// `lighthouse-metadata`'s `record_watch` so a regressed checkpoint
/// appends no history either.
pub fn progress_write_regresses(existing: WatchProgress, new: WatchProgress) -> bool {
    if existing.is_in_progress()
        && existing.position_secs >= PROGRESS_REGRESSION_PROTECTED_SECS
        && new.position_secs < MIN_RESUME_POSITION_SECS
        && new.position_secs < existing.position_secs
    {
        return true;
    }
    !existing.is_finished()
        && new.is_finished()
        && new.duration_secs > 0.0
        && existing.position_secs > new.duration_secs
}

impl Database {
    // ---- Playback progress & watch history ------------------------------

    /// Saves (inserting or replacing) playback progress for a movie, or
    /// for one episode when `episode` is `Some((season, episode))`.
    ///
    /// A transition into finished (core clamp) also appends one
    /// watch-history entry at `updated_at`, atomically with the
    /// progress upsert (STAT-1). Playback writers only save
    /// progress, while statistics and smart-collection facts are
    /// defined over history + progress: without this, a natural
    /// finish would exist only as a progress row — re-dated by
    /// every later finished save and erased by a rewatch — and
    /// streaks/activity would never see it. Repeated finished
    /// saves record nothing (no transition); finishing again after
    /// an unfinished save (a genuine rewatch) records a new entry.
    /// An identical history entry already present at `updated_at`
    /// (the `record_watch_history`-then-save pairing) is not
    /// duplicated.
    ///
    /// Monotonic guards (H-3): a write with an older `updated_at`
    /// than the stored row is a stale writer and is ignored, as
    /// is a regressed write per [`progress_write_regresses`]
    /// (near-zero over a substantial resume point, or a
    /// wrong-cut finished clamp). Intentional restart/rewatch/
    /// seek-back writes still apply.
    pub fn save_playback_progress(
        &self,
        profile_id: Uuid,
        media_id: &MediaId,
        episode: Option<(u32, u32)>,
        progress: WatchProgress,
        updated_at: i64,
    ) -> Result<()> {
        // Re-validate and clamp overshoot exactly as the constructor does.
        let progress = WatchProgress::new(progress.position_secs, progress.duration_secs)?;
        let key = match episode {
            Some((s, e)) => episode_key(s, e),
            None => String::new(),
        };
        self.transaction(|db| {
            // Existing row, for the monotonic guards below and
            // the finished-transition check. A missing or corrupt
            // row is not a state to preserve — including
            // wrong-typed columns (text/blob where REAL/INTEGER
            // belong, which SQLite affinity happily stores): read
            // raw values and coerce, so one corrupt row cannot
            // wedge every later checkpoint for this title into a
            // permanent error/retry loop; the upsert below simply
            // overwrites it. Readable fields still guard: a valid
            // position with a corrupt timestamp keeps the H-3
            // regression guard, only the stale check is skipped.
            let previous: Option<(Option<WatchProgress>, Option<i64>)> = db
                .conn
                .query_row(
                    "SELECT position_secs, duration_secs, updated_at \
                     FROM playback_progress \
                     WHERE profile_id = ?1 AND provider = ?2 \
                       AND external_id = ?3 AND episode_key = ?4",
                    params![
                        profile_id.to_string(),
                        media_id.provider,
                        media_id.external_id,
                        key
                    ],
                    |row| {
                        use rusqlite::types::Value;
                        let number = |index: usize| match row.get::<_, Value>(index) {
                            Ok(Value::Real(value)) => Some(value),
                            Ok(Value::Integer(value)) => Some(value as f64),
                            _ => None,
                        };
                        let existing = match (number(0), number(1)) {
                            (Some(position), Some(duration)) => {
                                WatchProgress::new(position, duration).ok()
                            }
                            _ => None,
                        };
                        let existing_updated_at = match row.get::<_, Value>(2) {
                            Ok(Value::Integer(value)) => Some(value),
                            Ok(Value::Real(value)) if value.is_finite() => Some(value as i64),
                            _ => None,
                        };
                        Ok((existing, existing_updated_at))
                    },
                )
                .optional()?;
            let (previous_progress, previous_updated_at) = previous.unwrap_or((None, None));
            // Stale writer: an older timestamp never rewinds
            // position or Continue Watching / Next Up ordering
            // (imports/checkpoint retries). Equal timestamps
            // still apply (same-second seek/pause writes).
            if previous_updated_at.is_some_and(|existing| updated_at < existing) {
                return Ok(());
            }
            if let Some(existing) = previous_progress {
                // H-3: regressed near-zero / wrong-cut-finished
                // writes never clobber the saved resume point.
                if progress_write_regresses(existing, progress) {
                    return Ok(());
                }
            }
            if progress.is_finished() {
                let was_finished = previous_progress.is_some_and(|previous| previous.is_finished());
                if !was_finished {
                    let already_recorded: bool = db.conn.query_row(
                        "SELECT EXISTS (SELECT 1 FROM watch_history \
                         WHERE profile_id = ?1 AND provider = ?2 \
                           AND external_id = ?3 AND episode_key = ?4 \
                           AND watched_at = ?5 AND position_secs = ?6 \
                           AND duration_secs = ?7)",
                        params![
                            profile_id.to_string(),
                            media_id.provider,
                            media_id.external_id,
                            key,
                            updated_at,
                            progress.position_secs,
                            progress.duration_secs
                        ],
                        |row| row.get(0),
                    )?;
                    if !already_recorded {
                        db.record_watch_history(
                            profile_id, media_id, episode, progress, updated_at,
                        )?;
                    }
                }
            }
            db.upsert_playback_progress(profile_id, media_id, episode, progress, updated_at)
        })
    }

    /// The raw progress upsert behind
    /// [`Database::save_playback_progress`] (which owns validation
    /// and the finished-transition history entry).
    fn upsert_playback_progress(
        &self,
        profile_id: Uuid,
        media_id: &MediaId,
        episode: Option<(u32, u32)>,
        progress: WatchProgress,
        updated_at: i64,
    ) -> Result<()> {
        let (key, season, ep) = match episode {
            Some((s, e)) => (episode_key(s, e), Some(s), Some(e)),
            None => (String::new(), None, None),
        };
        self.conn.execute(
            "INSERT INTO playback_progress (profile_id, provider, external_id, \
                 episode_key, season_number, episode_number, position_secs, \
                 duration_secs, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
             ON CONFLICT (profile_id, provider, external_id, episode_key) \
             DO UPDATE SET season_number = excluded.season_number, \
                 episode_number = excluded.episode_number, \
                 position_secs = excluded.position_secs, \
                 duration_secs = excluded.duration_secs, \
                 updated_at = excluded.updated_at",
            params![
                profile_id.to_string(),
                media_id.provider,
                media_id.external_id,
                key,
                season,
                ep,
                progress.position_secs,
                progress.duration_secs,
                updated_at,
            ],
        )?;
        Ok(())
    }

    /// Fetches saved progress for a movie/episode, if any.
    pub fn get_playback_progress(
        &self,
        profile_id: Uuid,
        media_id: &MediaId,
        episode: Option<(u32, u32)>,
    ) -> Result<Option<PlaybackRecord>> {
        let key = match episode {
            Some((s, e)) => episode_key(s, e),
            None => String::new(),
        };
        let mut stmt = self.conn.prepare(
            "SELECT season_number, episode_number, position_secs, \
                    duration_secs, updated_at \
             FROM playback_progress \
             WHERE profile_id = ?1 AND provider = ?2 AND external_id = ?3 \
               AND episode_key = ?4",
        )?;
        let row = stmt
            .query_row(
                params![
                    profile_id.to_string(),
                    media_id.provider,
                    media_id.external_id,
                    key
                ],
                |row| {
                    Ok((
                        row.get::<_, Option<u32>>(0)?,
                        row.get::<_, Option<u32>>(1)?,
                        row.get::<_, f64>(2)?,
                        row.get::<_, f64>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()?;
        match row {
            None => Ok(None),
            Some((season, ep, position_secs, duration_secs, updated_at)) => {
                // A single-row read fails typed on corrupt values
                // instead of handing callers a negative position;
                // overshoot clamps as WatchProgress::new does.
                if !position_secs.is_finite()
                    || !duration_secs.is_finite()
                    || position_secs < 0.0
                    || duration_secs < 0.0
                {
                    return Err(DbError::InvalidData(format!(
                        "corrupt playback progress: position {position_secs}, \
                         duration {duration_secs}"
                    )));
                }
                Ok(Some(PlaybackRecord {
                    profile_id,
                    media_id: media_id.clone(),
                    episode: episode_pair(season, ep),
                    progress: WatchProgress {
                        position_secs: if duration_secs > 0.0 {
                            position_secs.min(duration_secs)
                        } else {
                            position_secs
                        },
                        duration_secs,
                    },
                    updated_at,
                }))
            }
        }
    }

    /// Clears saved progress for a movie/episode. Returns `true` if a row
    /// was removed. Watch history is kept, so statistics and
    /// smart-collection Finished facts still see a past finish
    /// (use [`Database::mark_unwatched`] to erase both).
    pub fn clear_playback_progress(
        &self,
        profile_id: Uuid,
        media_id: &MediaId,
        episode: Option<(u32, u32)>,
    ) -> Result<bool> {
        let key = match episode {
            Some((s, e)) => episode_key(s, e),
            None => String::new(),
        };
        let changed = self.conn.execute(
            "DELETE FROM playback_progress \
             WHERE profile_id = ?1 AND provider = ?2 AND external_id = ?3 \
               AND episode_key = ?4",
            params![
                profile_id.to_string(),
                media_id.provider,
                media_id.external_id,
                key
            ],
        )?;
        Ok(changed > 0)
    }

    /// "Continue watching": started-but-unfinished items for a profile,
    /// most recently updated first. Finished items (remaining time
    /// within the core clamp
    /// `clamp(5% * duration, min(30s, 10% * duration), 180s)`; see
    /// `lighthouse_core::finished_threshold_secs`), unstarted items, and
    /// items with unknown duration are excluded — exactly the
    /// complement of [`WatchProgress::is_finished`] for started
    /// items. `limit` caps the result count.
    ///
    /// Dismissed cards (see [`Database::dismiss_continue_watching`])
    /// are hidden while playback is at or beyond the dismissal
    /// snapshot but has not advanced
    /// `DISMISSAL_RESURFACE_ADVANCE_SECS` past it; rewinding/restarting
    /// below the snapshot, or advancing past it, resurfaces the card.
    /// The tombstone itself is kept either way — only undo
    /// ([`Database::undismiss_continue_watching`]) deletes it.
    pub fn continue_watching(
        &self,
        profile_id: Uuid,
        limit: usize,
    ) -> Result<Vec<ContinueWatchingItem>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        // Corrupt rows are skipped in Rust, after SQL's LIMIT: a
        // type-corrupt newest row (text updated_at / year / season)
        // would otherwise consume a limit slot and hide a valid
        // card behind it. Fetch in batches of the still-needed
        // count, advancing OFFSET past every scanned row, until
        // the limit is filled with valid rows or a short batch
        // proves the set exhausted. The common no-corruption path
        // is exactly one query, as before.
        let mut items = Vec::new();
        let mut offset: i64 = 0;
        while items.len() < limit {
            let needed = i64::try_from(limit - items.len()).unwrap_or(i64::MAX);
            let mut stmt = self.conn.prepare(CONTINUE_WATCHING_SQL)?;
            let mut rows = stmt.query(params![
                profile_id.to_string(),
                FINISHED_REMAINING_FRACTION,
                FINISHED_THRESHOLD_MIN_SECS,
                FINISHED_THRESHOLD_MIN_FRACTION,
                FINISHED_THRESHOLD_MAX_SECS,
                needed,
                DISMISSAL_RESURFACE_ADVANCE_SECS,
                offset
            ])?;
            let mut scanned: i64 = 0;
            while let Some(row) = rows.next()? {
                scanned += 1;
                match progress_row_parts(row) {
                    Ok((media, episode, progress, updated_at)) => {
                        items.push(ContinueWatchingItem {
                            media,
                            episode,
                            progress,
                            updated_at,
                        });
                    }
                    Err(err) => tracing::warn!(%err, "skipping corrupt progress row"),
                }
            }
            if scanned < needed {
                break;
            }
            offset += scanned;
        }
        Ok(items)
    }

    /// Every playback-progress record for a profile, newest first
    /// (same-second ties break by media identity, then episode) —
    /// the raw set behind the Library watched/unfinished filters.
    ///
    /// Unlike [`Database::continue_watching`] nothing is filtered
    /// out: finished, unstarted, unknown-duration, and
    /// continue-watching-dismissed records are all included, each
    /// with its full media item. Derive filters from
    /// `entry.progress` with the core finished clamp:
    /// `is_finished()` is "watched", `is_in_progress()` is
    /// "unfinished". Other profiles' records are never included.
    /// Progress only (STAT-1/STAT-2): a history-only finish has no
    /// row here, so this set must not back statistics or
    /// smart-collection membership — those are history + progress
    /// semantics ([`Database::statistics`],
    /// [`Database::evaluate_smart_collection_rules`]).
    ///
    /// Unbounded: ~72 ms at 10k rows. UI paths must use
    /// [`Database::list_playback_progress_page`] instead; this
    /// remains for whole-set derivations (e.g. next-up) and tests.
    /// Corrupt rows are skipped (logged), never fatal.
    pub fn list_all_playback_progress(
        &self,
        profile_id: Uuid,
    ) -> Result<Vec<PlaybackProgressEntry>> {
        let mut stmt = self.conn.prepare(LIST_ALL_PLAYBACK_PROGRESS_SQL)?;
        let mut rows = stmt.query(params![profile_id.to_string()])?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            match progress_row_parts(row) {
                Ok((media, episode, progress, updated_at)) => {
                    entries.push(PlaybackProgressEntry {
                        media,
                        episode,
                        progress,
                        updated_at,
                    });
                }
                Err(err) => tracing::warn!(%err, "skipping corrupt progress row"),
            }
        }
        Ok(entries)
    }

    /// One keyset page of playback progress, newest first — the
    /// bounded replacement for [`Database::list_all_playback_progress`]
    /// (~72 ms at 10k rows, unbounded) on any UI path. Same raw
    /// set and order as `list_all` (finished/unstarted/dismissed
    /// included; derive watched/unfinished from `entry.progress`),
    /// but each call scans at most `limit + 1` rows regardless of
    /// library size or page depth.
    ///
    /// `limit` is clamped to [`PLAYBACK_PROGRESS_PAGE_MAX`];
    /// `limit == 0` returns an empty page with no cursor. Pass
    /// `page.next_cursor` back as `cursor` for the next page;
    /// `next_cursor == None` means exhausted. Corrupt rows are
    /// skipped (logged, counted in `skipped_corrupt`) and the
    /// cursor advances past them, so a page may hold fewer than
    /// `limit` entries without being the last page — always page
    /// on `next_cursor`, never on entry count.
    pub fn list_playback_progress_page(
        &self,
        profile_id: Uuid,
        limit: usize,
        cursor: Option<&PlaybackProgressCursor>,
    ) -> Result<PlaybackProgressPage> {
        let limit = limit.min(PLAYBACK_PROGRESS_PAGE_MAX);
        if limit == 0 {
            return Ok(PlaybackProgressPage {
                entries: Vec::new(),
                next_cursor: None,
                skipped_corrupt: 0,
            });
        }
        // Fetch one extra scanned row to know whether a next page
        // exists without a COUNT query.
        let fetch = i64::try_from(limit + 1).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare(match cursor {
            None => PLAYBACK_PROGRESS_PAGE_SQL,
            Some(_) => PLAYBACK_PROGRESS_PAGE_AFTER_SQL,
        })?;
        let mut rows = match cursor {
            None => stmt.query(params![profile_id.to_string(), fetch])?,
            Some(cursor) => stmt.query(params![
                profile_id.to_string(),
                cursor.updated_at,
                cursor.provider,
                cursor.external_id,
                cursor.episode_key,
                fetch
            ])?,
        };
        let mut entries = Vec::with_capacity(limit);
        let mut skipped_corrupt = 0_usize;
        let mut scanned = 0_usize;
        let mut last_cursor = None;
        while let Some(row) = rows.next()? {
            if scanned == limit {
                // The (limit+1)-th scanned row proves a next page;
                // it is not consumed — the cursor points at the
                // last consumed row so it is re-read next page.
                return Ok(PlaybackProgressPage {
                    entries,
                    next_cursor: last_cursor,
                    skipped_corrupt,
                });
            }
            scanned += 1;
            last_cursor = Some(progress_cursor(row));
            match progress_row_parts(row) {
                Ok((media, episode, progress, updated_at)) => {
                    entries.push(PlaybackProgressEntry {
                        media,
                        episode,
                        progress,
                        updated_at,
                    });
                }
                Err(err) => {
                    skipped_corrupt += 1;
                    tracing::warn!(%err, "skipping corrupt progress row");
                }
            }
        }
        Ok(PlaybackProgressPage {
            entries,
            next_cursor: None,
            skipped_corrupt,
        })
    }

    /// Total playback-progress rows for a profile (covering-index
    /// count; for "N items" labels alongside pagination).
    pub fn count_playback_progress(&self, profile_id: Uuid) -> Result<usize> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM playback_progress WHERE profile_id = ?1",
            params![profile_id.to_string()],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// Manually marks a movie/episode watched: progress becomes
    /// finished (`position == duration`) and a watch-history entry
    /// is recorded, atomically. Returns `true` on the transition
    /// to watched, `false` if it was already finished (idempotent:
    /// no duplicate history entry, `updated_at` untouched).
    ///
    /// Duration resolution: explicit `duration_secs` (must be
    /// finite and > 0) wins, then the existing progress row's
    /// duration, then the stored episode runtime. If none is
    /// known, a 1s/1s sentinel is stored — finished under the core
    /// clamp (unknown duration is never finished, so *some*
    /// duration must exist), with negligible statistics impact;
    /// a later real playback save overwrites it. Errors if the
    /// profile or media item does not exist.
    pub fn mark_watched(
        &self,
        profile_id: Uuid,
        media_id: &MediaId,
        episode: Option<(u32, u32)>,
        duration_secs: Option<f64>,
        now: i64,
    ) -> Result<bool> {
        if let Some(duration) = duration_secs {
            if !duration.is_finite() || duration <= 0.0 {
                return Err(ValidationError::OutOfRange {
                    field: "duration_secs",
                    value: duration.to_string(),
                }
                .into());
            }
        }
        self.transaction(|db| {
            let existing = db.get_playback_progress(profile_id, media_id, episode)?;
            if let Some(record) = &existing {
                if record.progress.is_finished() {
                    return Ok(false);
                }
            }
            let duration = duration_secs
                .or_else(|| {
                    existing
                        .as_ref()
                        .map(|record| record.progress.duration_secs)
                        .filter(|duration| *duration > 0.0)
                })
                .or_else(|| {
                    let (season, ep) = episode?;
                    db.conn
                        .query_row(
                            "SELECT runtime_secs FROM episodes \
                             WHERE provider = ?1 AND external_id = ?2 \
                               AND season_number = ?3 AND episode_number = ?4",
                            params![media_id.provider, media_id.external_id, season, ep],
                            |row| row.get::<_, Option<u32>>(0),
                        )
                        .optional()
                        .ok()
                        .flatten()
                        .flatten()
                        .map(f64::from)
                        .filter(|duration| *duration > 0.0)
                })
                .unwrap_or(1.0);
            let progress = WatchProgress::new(duration, duration)?;
            // Explicit user action: record the one history entry
            // (STAT-1) and upsert directly, bypassing the H-3
            // regression guard in `save_playback_progress` — a
            // deliberate mark-watched must win even when the
            // stored resume point lies past this duration.
            // Existing-finished returned above, so this is the
            // transition and records exactly once.
            db.record_watch_history(profile_id, media_id, episode, progress, now)?;
            db.upsert_playback_progress(profile_id, media_id, episode, progress, now)?;
            Ok(true)
        })
    }

    /// Manually marks a movie/episode unwatched: deletes its
    /// playback progress, its watch-history entries, and any
    /// continue-watching dismissal for the same card, atomically —
    /// so watched filters, next-up, and statistics all agree it
    /// was never watched. Scoped to the exact episode (`None` is
    /// the movie/series-level row only, not every episode).
    /// Returns `true` if anything was removed.
    pub fn mark_unwatched(
        &self,
        profile_id: Uuid,
        media_id: &MediaId,
        episode: Option<(u32, u32)>,
    ) -> Result<bool> {
        let key = dismissal_episode_key(episode);
        self.transaction(|db| {
            let mut removed = 0_usize;
            for table in [
                "playback_progress",
                "watch_history",
                "continue_watching_dismissals",
            ] {
                removed += db.conn.execute(
                    &format!(
                        "DELETE FROM {table} \
                         WHERE profile_id = ?1 AND provider = ?2 \
                           AND external_id = ?3 AND episode_key = ?4"
                    ),
                    params![
                        profile_id.to_string(),
                        media_id.provider,
                        media_id.external_id,
                        key
                    ],
                )?;
            }
            Ok(removed > 0)
        })
    }

    /// Deletes only a profile's watch-history rows (statistics
    /// activity/streaks and first-finish dating reset; playback
    /// progress — including a finished row, which statistics and
    /// smart collections still count as finished — and continue
    /// watching are kept). Returns rows deleted.
    pub fn clear_watch_history(&self, profile_id: Uuid) -> Result<usize> {
        let changed = self.conn.execute(
            "DELETE FROM watch_history WHERE profile_id = ?1",
            params![profile_id.to_string()],
        )?;
        Ok(changed)
    }

    /// The full "clear history" privacy action: watch history,
    /// playback progress, and continue-watching dismissals for a
    /// profile, atomically. Favorites, collections, and the media
    /// library itself are kept; other profiles are untouched.
    pub fn clear_history(&self, profile_id: Uuid) -> Result<ClearHistoryReport> {
        self.transaction(|db| {
            let watch_history = db.conn.execute(
                "DELETE FROM watch_history WHERE profile_id = ?1",
                params![profile_id.to_string()],
            )?;
            let playback_progress = db.conn.execute(
                "DELETE FROM playback_progress WHERE profile_id = ?1",
                params![profile_id.to_string()],
            )?;
            let dismissals = db.conn.execute(
                "DELETE FROM continue_watching_dismissals WHERE profile_id = ?1",
                params![profile_id.to_string()],
            )?;
            Ok(ClearHistoryReport {
                watch_history,
                playback_progress,
                dismissals,
            })
        })
    }

    /// Dismisses a continue-watching card ("remove from continue
    /// watching") by writing a tombstone; playback progress is kept,
    /// so resuming from the detail page still works and next-up
    /// derivation is unaffected. `episode` is the card's episode
    /// (`None` for a movie/series-level card; for a next-up card, the
    /// successor episode being suppressed). `position_secs` snapshots
    /// the card's current progress. Re-dismissing refreshes the
    /// snapshot. Returns `true` if this created a new tombstone,
    /// `false` if one already existed. Errors if the profile or media
    /// item doesn't exist (foreign-key violation).
    pub fn dismiss_continue_watching(
        &self,
        profile_id: Uuid,
        media_id: &MediaId,
        episode: Option<(u32, u32)>,
        position_secs: f64,
        dismissed_at: i64,
    ) -> Result<bool> {
        if !position_secs.is_finite() || position_secs < 0.0 {
            return Err(ValidationError::OutOfRange {
                field: "position_secs",
                value: position_secs.to_string(),
            }
            .into());
        }
        let key = dismissal_episode_key(episode);
        let inserted = self.conn.execute(
            "INSERT INTO continue_watching_dismissals \
                 (profile_id, provider, external_id, episode_key, \
                  position_secs, dismissed_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT (profile_id, provider, external_id, episode_key) \
             DO NOTHING",
            params![
                profile_id.to_string(),
                media_id.provider,
                media_id.external_id,
                key,
                position_secs,
                dismissed_at,
            ],
        )?;
        if inserted > 0 {
            return Ok(true);
        }
        self.conn.execute(
            "UPDATE continue_watching_dismissals \
             SET position_secs = ?5, dismissed_at = ?6 \
             WHERE profile_id = ?1 AND provider = ?2 AND external_id = ?3 \
               AND episode_key = ?4",
            params![
                profile_id.to_string(),
                media_id.provider,
                media_id.external_id,
                key,
                position_secs,
                dismissed_at,
            ],
        )?;
        Ok(false)
    }

    /// Undoes a dismissal by deleting its tombstone. Returns `true` if
    /// a tombstone was removed.
    pub fn undismiss_continue_watching(
        &self,
        profile_id: Uuid,
        media_id: &MediaId,
        episode: Option<(u32, u32)>,
    ) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM continue_watching_dismissals \
             WHERE profile_id = ?1 AND provider = ?2 AND external_id = ?3 \
               AND episode_key = ?4",
            params![
                profile_id.to_string(),
                media_id.provider,
                media_id.external_id,
                dismissal_episode_key(episode),
            ],
        )?;
        Ok(changed > 0)
    }

    /// Whether a dismissal tombstone exists for this card. Note this
    /// is tombstone existence, not card visibility: a card whose
    /// playback has advanced well past the snapshot resurfaces in
    /// [`Database::continue_watching`] while its tombstone remains.
    pub fn is_continue_watching_dismissed(
        &self,
        profile_id: Uuid,
        media_id: &MediaId,
        episode: Option<(u32, u32)>,
    ) -> Result<bool> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM continue_watching_dismissals \
                 WHERE profile_id = ?1 AND provider = ?2 AND external_id = ?3 \
                   AND episode_key = ?4",
                params![
                    profile_id.to_string(),
                    media_id.provider,
                    media_id.external_id,
                    dismissal_episode_key(episode),
                ],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// Lists a profile's dismissal tombstones, most recently dismissed
    /// first. Card derivation (next-up suppression, resurfacing) is
    /// the caller's job; this is the raw tombstone set.
    pub fn list_continue_watching_dismissals(
        &self,
        profile_id: Uuid,
    ) -> Result<Vec<ContinueWatchingDismissal>> {
        let mut stmt = self.conn.prepare(
            "SELECT provider, external_id, episode_key, position_secs, \
                    dismissed_at \
             FROM continue_watching_dismissals \
             WHERE profile_id = ?1 \
             ORDER BY dismissed_at DESC, provider, external_id, episode_key",
        )?;
        let mut rows = stmt.query(params![profile_id.to_string()])?;
        let mut dismissals = Vec::new();
        while let Some(row) = rows.next()? {
            // Corrupt-row isolation (DB-8): bad episode_key or
            // wrong-typed columns skip the row, never the list.
            let parsed = (|| -> Result<ContinueWatchingDismissal> {
                Ok(ContinueWatchingDismissal {
                    profile_id,
                    media_id: MediaId {
                        provider: row.get(0)?,
                        external_id: row.get(1)?,
                    },
                    episode: parse_episode_key(&row.get::<_, String>(2)?)?,
                    position_secs: row.get(3)?,
                    dismissed_at: row.get(4)?,
                })
            })();
            match parsed {
                Ok(dismissal) => dismissals.push(dismissal),
                Err(err) => tracing::warn!(%err, "skipping corrupt dismissal row"),
            }
        }
        Ok(dismissals)
    }

    /// Appends a watch-history entry. Returns the new row id.
    pub fn record_watch_history(
        &self,
        profile_id: Uuid,
        media_id: &MediaId,
        episode: Option<(u32, u32)>,
        progress: WatchProgress,
        watched_at: i64,
    ) -> Result<i64> {
        progress.validate()?;
        let (key, season, ep) = match episode {
            Some((s, e)) => (episode_key(s, e), Some(s), Some(e)),
            None => (String::new(), None, None),
        };
        self.conn.execute(
            "INSERT INTO watch_history (profile_id, provider, external_id, \
                 episode_key, season_number, episode_number, position_secs, \
                 duration_secs, watched_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                profile_id.to_string(),
                media_id.provider,
                media_id.external_id,
                key,
                season,
                ep,
                progress.position_secs,
                progress.duration_secs,
                watched_at,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    // ---- Collections ------------------------------------------------------
    //
    // Manual-collection writes enforce the same invariants as
    // smart collections (STAT-3): canonical names (trimmed,
    // whitespace-collapsed, length-capped, no control or bidi
    // embedding/override/isolate characters) and descriptions, uniqueness
    // per profile across manual **and** smart collections
    // case-insensitively, a per-profile cap, and the per-
    // collection item cap. Violations are typed
    // [`DbError::Validation`] errors, never raw SQLite constraint
    // text. Reads return legacy non-canonical rows as stored;
    // normalization happens on the next write.

    /// Every collection name in a profile, manual and smart
    /// together (the uniqueness universe), optionally excluding
    /// one manual collection (the one being renamed, so re-casing
    /// its own name is not a conflict — but a legacy smart
    /// collection sharing the name still is). Non-text stored
    /// names are corrupt rows: skipped and logged, as in lists.
    fn all_collection_names(
        &self,
        profile_id: Uuid,
        excluding_manual_id: Option<Uuid>,
    ) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT name FROM collections \
             WHERE profile_id = ?1 AND id <> ?2 \
             UNION ALL \
             SELECT name FROM smart_collections WHERE profile_id = ?1",
        )?;
        let excluding = excluding_manual_id
            .map(|id| id.to_string())
            .unwrap_or_default();
        let mut rows = stmt.query(params![profile_id.to_string(), excluding])?;
        let mut names = Vec::new();
        while let Some(row) = rows.next()? {
            match row.get::<_, String>(0) {
                Ok(name) => names.push(name),
                Err(err) => {
                    tracing::warn!(%err, "skipping corrupt collection name row")
                }
            }
        }
        Ok(names)
    }

    /// Creates a collection, including any items already in
    /// `collection.item_ids` (which must exist as media items), in
    /// order. The name and description are stored canonicalized
    /// (the caller's struct is unchanged). Enforces the declared
    /// invariants (section docs): canonical name unique across
    /// manual and smart collections case-insensitively,
    /// duplicate-free membership within the item cap, per-profile
    /// cap, existing profile and member items, unused id — all as
    /// typed [`DbError::Validation`]. The checks and the inserts
    /// run in one immediate transaction, so they cannot race
    /// another writer; a failure rolls the whole create back.
    pub fn create_collection(&self, collection: &Collection, now: i64) -> Result<()> {
        let (candidate, description) = prepare_manual_collection_write(collection, true)?;
        // Composable: joins an outer transaction as a savepoint.
        self.transaction(|db| {
            let profile_exists: bool = db.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM profiles WHERE id = ?1)",
                params![collection.profile_id.to_string()],
                |row| row.get(0),
            )?;
            if !profile_exists {
                return Err(ValidationError::OutOfRange {
                    field: "profile",
                    value: format!("no such profile: {}", collection.profile_id),
                }
                .into());
            }
            // Ids are unique across both kinds, not just within
            // manual collections: a caller-supplied id must not
            // shadow a smart collection's identity.
            let id_taken: bool = db.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM collections WHERE id = ?1) \
                 OR EXISTS(SELECT 1 FROM smart_collections WHERE id = ?1)",
                params![collection.id.to_string()],
                |row| row.get(0),
            )?;
            if id_taken {
                return Err(ValidationError::OutOfRange {
                    field: "collection id",
                    value: format!("{} already exists", collection.id),
                }
                .into());
            }
            let count: i64 = db.conn.query_row(
                "SELECT COUNT(*) FROM collections WHERE profile_id = ?1",
                params![collection.profile_id.to_string()],
                |row| row.get(0),
            )?;
            if count >= MAX_MANUAL_COLLECTIONS_PER_PROFILE as i64 {
                return Err(ValidationError::OutOfRange {
                    field: "collections",
                    value: format!(
                        "profile already has the maximum of \
                         {MAX_MANUAL_COLLECTIONS_PER_PROFILE} collections"
                    ),
                }
                .into());
            }
            let existing = db.all_collection_names(collection.profile_id, None)?;
            let canonical =
                ensure_name_available(existing.iter().map(String::as_str), &candidate, None)
                    .map_err(manual_collection_error)?;
            db.conn
                .execute(
                    "INSERT INTO collections (id, profile_id, name, description, \
                     created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![
                        collection.id.to_string(),
                        collection.profile_id.to_string(),
                        canonical,
                        description,
                        now,
                    ],
                )
                .map_err(|err| map_manual_write_error(err, &canonical))?;
            for (position, item_id) in collection.item_ids.iter().enumerate() {
                // Duplicates were rejected up front and the
                // collection row was just inserted, so a constraint
                // failure here is the media-item foreign key.
                db.conn
                    .execute(
                        "INSERT INTO collection_items (collection_id, provider, \
                         external_id, position, added_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            collection.id.to_string(),
                            item_id.provider,
                            item_id.external_id,
                            i64::try_from(position).unwrap_or(i64::MAX),
                            now,
                        ],
                    )
                    .map_err(|err| map_collection_item_write_error(err, item_id))?;
            }
            Ok(())
        })
    }

    /// Updates a collection's name/description (not its items),
    /// bumping `updated_at`. Returns `true` if the collection
    /// existed. Enforces the same invariants as create (canonical
    /// name unique across both kinds), excluding the collection
    /// itself from the name check; the owning profile never
    /// changes, so a `collection.profile_id` that disagrees with
    /// the stored owner is a typed error rather than a silent
    /// move. Item ids in the struct are ignored, so renaming a
    /// legacy over-cap collection still works.
    pub fn update_collection(&self, collection: &Collection, now: i64) -> Result<bool> {
        let (candidate, description) = prepare_manual_collection_write(collection, false)?;
        self.transaction(|db| {
            let stored_profile_id = db
                .conn
                .query_row(
                    "SELECT profile_id FROM collections WHERE id = ?1",
                    params![collection.id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            let Some(stored_profile_id) = stored_profile_id else {
                return Ok(false);
            };
            let stored_profile_id = parse_uuid(&stored_profile_id)?;
            if stored_profile_id != collection.profile_id {
                return Err(ValidationError::OutOfRange {
                    field: "profile",
                    value: "does not match the collection's owning profile".to_owned(),
                }
                .into());
            }
            let existing = db.all_collection_names(stored_profile_id, Some(collection.id))?;
            let canonical =
                ensure_name_available(existing.iter().map(String::as_str), &candidate, None)
                    .map_err(manual_collection_error)?;
            let changed = db
                .conn
                .execute(
                    "UPDATE collections SET name = ?2, description = ?3, updated_at = ?4 \
                     WHERE id = ?1",
                    params![collection.id.to_string(), canonical, description, now],
                )
                .map_err(|err| map_manual_write_error(err, &canonical))?;
            Ok(changed > 0)
        })
    }

    /// Deletes a collection and its item links (media items are kept).
    pub fn delete_collection(&self, id: Uuid) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM collections WHERE id = ?1",
            params![id.to_string()],
        )?;
        Ok(changed > 0)
    }

    /// Fetches one collection with its item ids in display order.
    pub fn get_collection(&self, id: Uuid) -> Result<Option<Collection>> {
        let mut stmt = self
            .conn
            .prepare("SELECT profile_id, name, description FROM collections WHERE id = ?1")?;
        let row = stmt
            .query_row(params![id.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .optional()?;
        match row {
            Some((profile_id, name, description)) => Ok(Some(Collection {
                id,
                profile_id: parse_uuid(&profile_id)?,
                name,
                description,
                item_ids: self.collection_item_ids(id)?,
            })),
            None => Ok(None),
        }
    }

    /// Lists a profile's collections (with item ids), oldest first
    /// (case-insensitive name tie-break). Legacy non-canonical
    /// names are returned as stored; normalization happens on the
    /// next write, not on read.
    pub fn list_collections(&self, profile_id: Uuid) -> Result<Vec<Collection>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, description FROM collections \
             WHERE profile_id = ?1 ORDER BY created_at, name COLLATE NOCASE, id",
        )?;
        let mut rows = stmt.query(params![profile_id.to_string()])?;
        let mut raw = Vec::new();
        while let Some(row) = rows.next()? {
            // Corrupt-row isolation (DB-8): bad uuid or
            // wrong-typed columns skip the row, never the list.
            let parsed = (|| -> Result<(Uuid, String, Option<String>)> {
                Ok((
                    parse_uuid(&row.get::<_, String>(0)?)?,
                    row.get(1)?,
                    row.get(2)?,
                ))
            })();
            match parsed {
                Ok(entry) => raw.push(entry),
                Err(err) => tracing::warn!(%err, "skipping corrupt collection row"),
            }
        }
        drop(rows);
        drop(stmt);
        let mut collections = Vec::new();
        for (id, name, description) in raw {
            collections.push(Collection {
                id,
                profile_id,
                name,
                description,
                item_ids: self.collection_item_ids(id)?,
            });
        }
        Ok(collections)
    }

    fn collection_item_ids(&self, collection_id: Uuid) -> Result<Vec<MediaId>> {
        let mut stmt = self.conn.prepare(
            "SELECT provider, external_id FROM collection_items \
             WHERE collection_id = ?1 ORDER BY position, added_at",
        )?;
        let mut rows = stmt.query(params![collection_id.to_string()])?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            // Corrupt-row isolation (DB-8).
            let parsed = (|| -> Result<MediaId> {
                Ok(MediaId {
                    provider: row.get(0)?,
                    external_id: row.get(1)?,
                })
            })();
            match parsed {
                Ok(id) => ids.push(id),
                Err(err) => tracing::warn!(%err, "skipping corrupt collection item row"),
            }
        }
        Ok(ids)
    }

    /// Appends an item to the end of a collection. Returns `true`
    /// if newly added, `false` if already present (including at
    /// the item cap: re-adding a member is idempotent, never an
    /// error). A distinct item past [`MAX_COLLECTION_ITEMS`], a
    /// nonexistent collection or media item, and an invalid media
    /// id are typed [`DbError::Validation`] errors. Checks and
    /// insert run in one immediate transaction.
    pub fn add_collection_item(
        &self,
        collection_id: Uuid,
        media_id: &MediaId,
        now: i64,
    ) -> Result<bool> {
        media_id.validate()?;
        self.transaction(|db| {
            let collection_exists: bool = db.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM collections WHERE id = ?1)",
                params![collection_id.to_string()],
                |row| row.get(0),
            )?;
            if !collection_exists {
                return Err(ValidationError::OutOfRange {
                    field: "collection",
                    value: format!("no such collection: {collection_id}"),
                }
                .into());
            }
            let media_exists: bool = db.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM media_items \
                 WHERE provider = ?1 AND external_id = ?2)",
                params![media_id.provider, media_id.external_id],
                |row| row.get(0),
            )?;
            if !media_exists {
                return Err(ValidationError::OutOfRange {
                    field: "collection items",
                    value: format!("no such media item: {media_id}"),
                }
                .into());
            }
            let already_member: bool = db.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM collection_items \
                 WHERE collection_id = ?1 AND provider = ?2 AND external_id = ?3)",
                params![
                    collection_id.to_string(),
                    media_id.provider,
                    media_id.external_id
                ],
                |row| row.get(0),
            )?;
            if already_member {
                return Ok(false);
            }
            let count: i64 = db.conn.query_row(
                "SELECT COUNT(*) FROM collection_items WHERE collection_id = ?1",
                params![collection_id.to_string()],
                |row| row.get(0),
            )?;
            if count >= MAX_COLLECTION_ITEMS as i64 {
                return Err(manual_collection_error(CollectionError::TooManyItems));
            }
            let max_position: Option<i64> = db.conn.query_row(
                "SELECT MAX(position) FROM collection_items WHERE collection_id = ?1",
                params![collection_id.to_string()],
                |row| row.get(0),
            )?;
            let position = match max_position {
                None => 0,
                Some(max) => match max.checked_add(1) {
                    Some(position) => position,
                    // A legacy/corrupt row already sits at
                    // i64::MAX, so MAX(position) + 1 would overflow
                    // in SQL. Renumber the (cap-bounded) members
                    // densely in display order, then append.
                    None => {
                        let mut stmt = db.conn.prepare(
                            "SELECT provider, external_id FROM collection_items \
                             WHERE collection_id = ?1 \
                             ORDER BY position, added_at, provider, external_id",
                        )?;
                        let mut rows = stmt.query(params![collection_id.to_string()])?;
                        let mut members = Vec::new();
                        while let Some(row) = rows.next()? {
                            members.push((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
                        }
                        drop(rows);
                        drop(stmt);
                        for (index, (provider, external_id)) in members.iter().enumerate() {
                            db.conn.execute(
                                "UPDATE collection_items SET position = ?4 \
                                 WHERE collection_id = ?1 AND provider = ?2 \
                                   AND external_id = ?3",
                                params![
                                    collection_id.to_string(),
                                    provider,
                                    external_id,
                                    i64::try_from(index).unwrap_or(i64::MAX),
                                ],
                            )?;
                        }
                        i64::try_from(members.len()).unwrap_or(i64::MAX)
                    }
                },
            };
            let changed = db
                .conn
                .execute(
                    "INSERT INTO collection_items (collection_id, provider, external_id, \
                         position, added_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5) \
                     ON CONFLICT (collection_id, provider, external_id) DO NOTHING",
                    params![
                        collection_id.to_string(),
                        media_id.provider,
                        media_id.external_id,
                        position,
                        now
                    ],
                )
                .map_err(|err| map_collection_item_write_error(err, media_id))?;
            Ok(changed > 0)
        })
    }

    /// Removes an item from a collection. Returns `true` if removed.
    pub fn remove_collection_item(&self, collection_id: Uuid, media_id: &MediaId) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM collection_items \
             WHERE collection_id = ?1 AND provider = ?2 AND external_id = ?3",
            params![
                collection_id.to_string(),
                media_id.provider,
                media_id.external_id
            ],
        )?;
        Ok(changed > 0)
    }

    /// Lists a collection's items (full media items) in display order.
    pub fn list_collection_items(&self, collection_id: Uuid) -> Result<Vec<MediaItem>> {
        let mut stmt = self.conn.prepare(
            "SELECT m.provider, m.external_id, m.kind, m.title, m.year, \
                    m.genres_json, m.poster_url, m.backdrop_url, \
                    m.description, m.rating \
             FROM collection_items ci \
             JOIN media_items m \
               ON m.provider = ci.provider AND m.external_id = ci.external_id \
             WHERE ci.collection_id = ?1 \
             ORDER BY ci.position, ci.added_at",
        )?;
        let mut rows = stmt.query(params![collection_id.to_string()])?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            // Corrupt-row isolation: skip (logged) rather than
            // failing the whole list.
            match media_from_row(row, 0) {
                Ok(item) => items.push(item),
                Err(err) => tracing::warn!(%err, "skipping corrupt media row"),
            }
        }
        Ok(items)
    }
}

impl Database {
    // ---- App settings -----------------------------------------------------

    /// Sets an app-wide setting (any JSON value), replacing any previous.
    pub fn set_app_setting(&self, key: &str, value: &serde_json::Value, now: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO app_settings (key, value_json, updated_at) \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, \
                 updated_at = excluded.updated_at",
            params![key, serde_json::to_string(value)?, now],
        )?;
        Ok(())
    }

    /// Gets an app-wide setting, or `None` if never set.
    pub fn get_app_setting(&self, key: &str) -> Result<Option<serde_json::Value>> {
        match self.get_app_setting_raw(key)? {
            Some(json) => Ok(Some(serde_json::from_str(&json)?)),
            None => Ok(None),
        }
    }

    /// Gets an app-wide setting's stored JSON text verbatim, or
    /// `None` if never set. For callers that must distinguish
    /// "absent" from "present but corrupt" and quarantine the raw
    /// bytes instead of silently treating corruption as absence
    /// (registry lifecycle state).
    pub fn get_app_setting_raw(&self, key: &str) -> Result<Option<String>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value_json FROM app_settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw)
    }

    /// Deletes an app-wide setting. Returns `true` if one existed.
    pub fn delete_app_setting(&self, key: &str) -> Result<bool> {
        let changed = self
            .conn
            .execute("DELETE FROM app_settings WHERE key = ?1", params![key])?;
        Ok(changed > 0)
    }

    // ---- Installed extensions & their settings ----------------------------

    /// Records an extension install, or updates the record if the same
    /// extension id is reinstalled/upgraded (`installed_at` is preserved).
    ///
    /// The record is domain-validated first
    /// ([`DbError::InvalidData`] for an empty/oversized/control-char
    /// id, name, version, or URL, an over-cap raw manifest, or a
    /// negative timestamp; nothing is stored). If the endpoint
    /// (`manifest_url`/`transport_url`) changes, any recorded
    /// health is cleared in the same transaction: reachability of
    /// the old endpoint says nothing about the new one, and a
    /// same-id reinstall from elsewhere must not inherit a healthy
    /// (or degraded) reputation. A same-endpoint refresh/reinstall
    /// preserves health.
    pub fn install_extension(&self, extension: &InstalledExtension) -> Result<()> {
        validate_installed_extension(extension)?;
        self.transaction(|db| {
            let previous: Option<(Option<String>, Option<String>)> = db
                .conn
                .query_row(
                    "SELECT manifest_url, transport_url FROM installed_extensions \
                     WHERE id = ?1",
                    params![extension.id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            db.conn.execute(
                "INSERT INTO installed_extensions (id, name, version, manifest_url, \
                     transport_url, manifest_json, enabled, installed_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
                 ON CONFLICT (id) DO UPDATE SET name = excluded.name, \
                     version = excluded.version, \
                     manifest_url = excluded.manifest_url, \
                     transport_url = excluded.transport_url, \
                     manifest_json = excluded.manifest_json, \
                     enabled = excluded.enabled, \
                     updated_at = excluded.updated_at",
                params![
                    extension.id,
                    extension.name,
                    extension.version,
                    extension.manifest_url,
                    extension.transport_url,
                    extension.manifest_json,
                    i64::from(extension.enabled),
                    extension.installed_at,
                    extension.updated_at,
                ],
            )?;
            if let Some((manifest_url, transport_url)) = previous {
                if manifest_url != extension.manifest_url
                    || transport_url != extension.transport_url
                {
                    db.conn.execute(
                        "DELETE FROM extension_health WHERE extension_id = ?1",
                        params![extension.id],
                    )?;
                }
            }
            Ok(())
        })
    }

    /// One installed extension by id (primary-key lookup), or
    /// `None` if not installed. Prefer this over scanning
    /// [`Self::list_installed_extensions`] for single-addon
    /// management/health queries. A corrupt row is an error here,
    /// not a silent `None`: the caller asked about this addon
    /// specifically (list queries skip corrupt rows instead).
    pub fn get_installed_extension(&self, id: &str) -> Result<Option<InstalledExtension>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {EXTENSION_COLUMNS} FROM installed_extensions WHERE id = ?1"
        ))?;
        let mut rows = stmt.query(params![id])?;
        match rows.next()? {
            Some(row) => Ok(Some(extension_from_row(row)?)),
            None => Ok(None),
        }
    }

    /// Lists installed extensions, oldest install first.
    pub fn list_installed_extensions(&self) -> Result<Vec<InstalledExtension>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {EXTENSION_COLUMNS} FROM installed_extensions \
             ORDER BY installed_at, name"
        ))?;
        let mut rows = stmt.query([])?;
        let mut extensions = Vec::new();
        while let Some(row) = rows.next()? {
            // Corrupt-row isolation (DB-8): one wrong-typed
            // extension row must not hide every installed addon.
            match extension_from_row(row) {
                Ok(extension) => extensions.push(extension),
                Err(err) => tracing::warn!(%err, "skipping corrupt extension row"),
            }
        }
        Ok(extensions)
    }

    /// Enables or disables an installed extension.
    /// Returns `true` if the extension exists.
    ///
    /// Enabling an extension with no transport URL — the state
    /// token erasure deliberately leaves behind, or a legacy
    /// record that never had one — is [`DbError::InvalidData`],
    /// not a silent success: it cannot answer any request, and
    /// an "enabled but unconfigured" addon only surfaces later
    /// as a per-catalog error row. Reinstall/reconfigure it
    /// first. Disabling is always allowed. This gate is about
    /// configurability only; `adult`/`p2p`/`configurationRequired`
    /// opt-in policy stays in the service layer, which owns the
    /// parsed manifest.
    pub fn set_extension_enabled(&self, id: &str, enabled: bool, now: i64) -> Result<bool> {
        validate_extension_timestamp("updated_at", now)?;
        if enabled {
            let transport_url: Option<Option<String>> = self
                .conn
                .query_row(
                    "SELECT transport_url FROM installed_extensions WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()?;
            match transport_url {
                None => return Ok(false),
                Some(None) => {
                    return Err(DbError::InvalidData(
                        "extension has no transport URL; reinstall it before enabling".into(),
                    ));
                }
                Some(Some(_)) => {}
            }
        }
        let changed = self.conn.execute(
            "UPDATE installed_extensions SET enabled = ?2, updated_at = ?3 \
             WHERE id = ?1",
            params![id, i64::from(enabled), now],
        )?;
        Ok(changed > 0)
    }

    // ---- Extension health (schema v7) -----------------------------------
    //
    // Bookkeeping only: recording an outcome never enables or
    // disables the extension. The fan-out caller owns any
    // degraded/circuit-breaker policy and feeds it from
    // `consecutive_failures` / `last_checked_at`.

    /// Records a successful addon interaction at `now`: clears the
    /// consecutive-failure count and last error kind. Returns
    /// `false` if the extension is not installed (nothing is
    /// stored). Timestamps never move backwards, so a skewed
    /// clock cannot make a fresh outcome look stale.
    pub fn record_extension_success(&self, id: &str, now: i64) -> Result<bool> {
        validate_extension_id(id)?;
        validate_extension_timestamp("last_checked_at", now)?;
        let changed = self.conn.execute(
            "INSERT INTO extension_health (extension_id, last_checked_at, \
                 last_success_at, last_failure_at, consecutive_failures, \
                 last_error_kind) \
             SELECT id, ?2, ?2, NULL, 0, NULL FROM installed_extensions \
             WHERE id = ?1 \
             ON CONFLICT (extension_id) DO UPDATE SET \
                 last_checked_at = MAX(last_checked_at, excluded.last_checked_at), \
                 last_success_at = MAX(COALESCE(last_success_at, 0), \
                                       excluded.last_success_at), \
                 consecutive_failures = 0, \
                 last_error_kind = NULL",
            params![id, now],
        )?;
        Ok(changed > 0)
    }

    /// Records a failed addon interaction at `now`, categorized by
    /// `kind` (never free text — see [`ExtensionErrorKind`]):
    /// increments the saturating consecutive-failure count.
    /// Returns `false` if the extension is not installed.
    pub fn record_extension_failure(
        &self,
        id: &str,
        kind: ExtensionErrorKind,
        now: i64,
    ) -> Result<bool> {
        validate_extension_id(id)?;
        validate_extension_timestamp("last_checked_at", now)?;
        let changed = self.conn.execute(
            "INSERT INTO extension_health (extension_id, last_checked_at, \
                 last_success_at, last_failure_at, consecutive_failures, \
                 last_error_kind) \
             SELECT id, ?3, NULL, ?3, 1, ?2 FROM installed_extensions \
             WHERE id = ?1 \
             ON CONFLICT (extension_id) DO UPDATE SET \
                 last_checked_at = MAX(last_checked_at, excluded.last_checked_at), \
                 last_failure_at = MAX(COALESCE(last_failure_at, 0), \
                                       excluded.last_failure_at), \
                 consecutive_failures = MIN(consecutive_failures + 1, ?4), \
                 last_error_kind = excluded.last_error_kind",
            params![
                id,
                kind.as_str(),
                now,
                EXTENSION_HEALTH_MAX_CONSECUTIVE_FAILURES
            ],
        )?;
        Ok(changed > 0)
    }

    /// Health of one extension, or `None` if it is not installed
    /// or no outcome has been recorded yet.
    pub fn get_extension_health(&self, id: &str) -> Result<Option<ExtensionHealth>> {
        let mut stmt = self.conn.prepare(
            "SELECT extension_id, last_checked_at, last_success_at, \
                    last_failure_at, consecutive_failures, last_error_kind \
             FROM extension_health WHERE extension_id = ?1",
        )?;
        let mut rows = stmt.query(params![id])?;
        match rows.next()? {
            Some(row) => Ok(Some(extension_health_from_row(row)?)),
            None => Ok(None),
        }
    }

    /// Health of every extension with a recorded outcome, by
    /// extension id. Corrupt rows are skipped with a warning, as
    /// in [`Self::list_installed_extensions`].
    pub fn list_extension_health(&self) -> Result<Vec<ExtensionHealth>> {
        let mut stmt = self.conn.prepare(
            "SELECT extension_id, last_checked_at, last_success_at, \
                    last_failure_at, consecutive_failures, last_error_kind \
             FROM extension_health ORDER BY extension_id",
        )?;
        let mut rows = stmt.query([])?;
        let mut health = Vec::new();
        while let Some(row) = rows.next()? {
            match extension_health_from_row(row) {
                Ok(entry) => health.push(entry),
                Err(err) => tracing::warn!(%err, "skipping corrupt extension health row"),
            }
        }
        Ok(health)
    }

    /// Forgets one extension's recorded health (the next outcome
    /// starts a fresh row). Returns `true` if a row existed.
    pub fn clear_extension_health(&self, id: &str) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM extension_health WHERE extension_id = ?1",
            params![id],
        )?;
        Ok(changed > 0)
    }

    /// Removes an extension, its settings, and every cached-metadata
    /// row that addon produced (catalog/search/meta responses), so
    /// uninstalling actually forgets the addon — including any legacy
    /// `catalog:v1` keys that embedded plaintext search text. Cache
    /// rows are matched by the length-prefixed addon-id component the
    /// metadata service writes into every key
    /// (`catalog:v{1,2}|<len>:<id>|…`, `meta:v1|<len>:<id>|…`); other
    /// addons' rows are untouched. Orphaned cache/settings rows are
    /// purged even if the extension record itself is already gone.
    /// Returns `true` if it was installed.
    pub fn uninstall_extension(&self, id: &str) -> Result<bool> {
        // Atomic (DB-10): cache purge + settings + extension row
        // commit together or not at all — a failure midway must
        // not leave the extension installed but its settings and
        // cache already gone.
        self.transaction(|db| {
            db.purge_extension_cache(id)?;
            db.conn.execute(
                "DELETE FROM extension_settings WHERE extension_id = ?1",
                params![id],
            )?;
            // FK cascade covers the installed case; this also
            // purges an orphaned health row, like settings/cache.
            db.conn.execute(
                "DELETE FROM extension_health WHERE extension_id = ?1",
                params![id],
            )?;
            let changed = db.conn.execute(
                "DELETE FROM installed_extensions WHERE id = ?1",
                params![id],
            )?;
            Ok(changed > 0)
        })
    }

    /// Deletes only the `cached_metadata` rows belonging to extension
    /// `id` (see [`Self::uninstall_extension`] for the key format).
    /// Returns how many rows were deleted.
    pub fn purge_extension_cache(&self, id: &str) -> Result<usize> {
        let escaped = escape_like(id);
        let len = id.len();
        let changed = self.conn.execute(
            "DELETE FROM cached_metadata WHERE \
                 cache_key LIKE ?1 ESCAPE '\\' \
              OR cache_key LIKE ?2 ESCAPE '\\' \
              OR cache_key LIKE ?3 ESCAPE '\\'",
            params![
                format!("catalog:v1|{len}:{escaped}|%"),
                format!("catalog:v2|{len}:{escaped}|%"),
                format!("meta:v1|{len}:{escaped}|%"),
            ],
        )?;
        Ok(changed)
    }

    /// Sets a per-extension setting (any JSON value). The key must
    /// be a clean identifier-sized string and the serialized value
    /// at most [`EXTENSION_SETTING_VALUE_MAX_BYTES`]; settings are
    /// configuration, not a blob store. A setting for a
    /// not-installed extension fails on the foreign key.
    pub fn set_extension_setting(
        &self,
        extension_id: &str,
        key: &str,
        value: &serde_json::Value,
        now: i64,
    ) -> Result<()> {
        validate_extension_text("setting key", key, EXTENSION_SETTING_KEY_MAX_CHARS)?;
        validate_extension_timestamp("updated_at", now)?;
        let value_json = serde_json::to_string(value)?;
        if value_json.len() > EXTENSION_SETTING_VALUE_MAX_BYTES {
            return Err(DbError::InvalidData(format!(
                "extension setting value exceeds {EXTENSION_SETTING_VALUE_MAX_BYTES} bytes"
            )));
        }
        self.conn.execute(
            "INSERT INTO extension_settings (extension_id, key, value_json, updated_at) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (extension_id, key) DO UPDATE SET \
                 value_json = excluded.value_json, \
                 updated_at = excluded.updated_at",
            params![extension_id, key, value_json, now],
        )?;
        Ok(())
    }

    /// Deletes one per-extension setting. Returns `true` if it existed.
    pub fn delete_extension_setting(&self, extension_id: &str, key: &str) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM extension_settings WHERE extension_id = ?1 AND key = ?2",
            params![extension_id, key],
        )?;
        Ok(changed > 0)
    }

    /// Gets a per-extension setting, or `None` if never set.
    pub fn get_extension_setting(
        &self,
        extension_id: &str,
        key: &str,
    ) -> Result<Option<serde_json::Value>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value_json FROM extension_settings \
                 WHERE extension_id = ?1 AND key = ?2",
                params![extension_id, key],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(json) => Ok(Some(serde_json::from_str(&json)?)),
            None => Ok(None),
        }
    }

    // ---- Cached metadata ----------------------------------------------------

    /// Stores a cached metadata payload under `cache_key`, valid until
    /// `expires_at` (Unix seconds, exclusive). Replaces any previous entry.
    ///
    /// Amortized bound (T15-2): writes accumulate in a per-handle
    /// byte counter; once [`CACHED_METADATA_PURGE_INTERVAL_BYTES`]
    /// have been written since the last purge, this put also runs
    /// [`Self::purge_cache_to_byte_limit`] at `fetched_at` (callers
    /// pass their fetch time, i.e. ~now) against
    /// [`CACHED_METADATA_MAX_BYTES`]. Replacement puts count their
    /// full size too, so the counter only ever over-estimates growth
    /// and purges slightly early — never late. The just-written row
    /// is the newest, so oldest-first eviction keeps it unless it
    /// alone exceeds the bound. A purge error is propagated even
    /// though the row itself was stored.
    pub fn put_cached_metadata(
        &self,
        cache_key: &str,
        payload: &serde_json::Value,
        fetched_at: i64,
        expires_at: i64,
    ) -> Result<()> {
        let payload_json = serde_json::to_string(payload)?;
        let written = (cache_key.len() + payload_json.len()) as i64;
        self.conn.execute(
            "INSERT INTO cached_metadata (cache_key, payload_json, fetched_at, expires_at) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (cache_key) DO UPDATE SET \
                 payload_json = excluded.payload_json, \
                 fetched_at = excluded.fetched_at, \
                 expires_at = excluded.expires_at",
            params![cache_key, payload_json, fetched_at, expires_at],
        )?;
        let since_purge = self
            .cached_metadata_bytes_since_purge
            .get()
            .saturating_add(written);
        if since_purge >= CACHED_METADATA_PURGE_INTERVAL_BYTES {
            self.cached_metadata_bytes_since_purge.set(0);
            self.purge_cache_to_byte_limit(fetched_at, CACHED_METADATA_MAX_BYTES)?;
        } else {
            self.cached_metadata_bytes_since_purge.set(since_purge);
        }
        Ok(())
    }

    /// Cached payloads whose key starts with `prefix` and whose JSON
    /// contains `needle`, newest first. Expired rows are included:
    /// callers use them as descriptive fallbacks.
    pub fn cached_metadata_containing(
        &self,
        prefix: &str,
        needle: &str,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT payload_json FROM cached_metadata \
             WHERE substr(cache_key, 1, length(?1)) = ?1 \
               AND instr(payload_json, ?2) > 0 \
             ORDER BY fetched_at DESC LIMIT ?3",
        )?;
        let rows = statement
            .query_map(params![prefix, needle, limit as i64], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|raw| serde_json::from_str(&raw).ok())
            .collect())
    }

    /// Gets a cached payload if present and not expired at `now`.
    /// Expired entries are deleted on read and reported as missing.
    pub fn get_cached_metadata(
        &self,
        cache_key: &str,
        now: i64,
    ) -> Result<Option<serde_json::Value>> {
        let row: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT payload_json, expires_at FROM cached_metadata \
                 WHERE cache_key = ?1",
                params![cache_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match row {
            Some((json, expires_at)) if expires_at > now => Ok(Some(serde_json::from_str(&json)?)),
            Some(_) => {
                self.conn.execute(
                    "DELETE FROM cached_metadata WHERE cache_key = ?1",
                    params![cache_key],
                )?;
                Ok(None)
            }
            None => Ok(None),
        }
    }

    /// Deletes every cache entry expired at `now`. Returns how many.
    pub fn purge_expired_cache(&self, now: i64) -> Result<usize> {
        let changed = self.conn.execute(
            "DELETE FROM cached_metadata WHERE expires_at <= ?1",
            params![now],
        )?;
        Ok(changed)
    }

    /// Bounds the metadata cache: deletes every entry expired at
    /// `now`, then evicts oldest-first (by `fetched_at`, then
    /// `expires_at`, then key) until the estimated stored size is at
    /// most `max_bytes`. The estimate is the sum of key+payload byte
    /// lengths (page/row overhead excluded), so the table's on-disk
    /// footprint can exceed `max_bytes` somewhat; freed pages are
    /// reused by later writes. A negative `max_bytes` is treated as
    /// 0 (empty the cache). Returns how many entries were deleted in
    /// total. Pass [`CACHED_METADATA_MAX_BYTES`] for the standard
    /// 64 MiB bound.
    pub fn purge_cache_to_byte_limit(&self, now: i64, max_bytes: i64) -> Result<usize> {
        let mut deleted = self.purge_expired_cache(now)?;
        let max_bytes = max_bytes.max(0);
        // Evict the oldest prefix whose removal brings the remainder
        // under the limit: a row goes if the size remaining *before*
        // deleting it still exceeds the limit.
        let evicted = self.conn.execute(
            "DELETE FROM cached_metadata WHERE cache_key IN ( \
                 SELECT cache_key FROM ( \
                     SELECT cache_key, \
                            SUM(size) OVER ( \
                                ORDER BY fetched_at, expires_at, cache_key \
                            ) AS cumulative, \
                            size, \
                            SUM(size) OVER () AS total \
                     FROM ( \
                         SELECT cache_key, fetched_at, expires_at, \
                                LENGTH(CAST(cache_key AS BLOB)) \
                                    + LENGTH(CAST(payload_json AS BLOB)) AS size \
                         FROM cached_metadata \
                     ) \
                 ) \
                 WHERE total - (cumulative - size) > ?1 \
             )",
            params![max_bytes],
        )?;
        deleted += evicted;
        Ok(deleted)
    }

    // ---- Media provenance ---------------------------------------------------

    /// Records (or re-confirms) one attribution for a title.
    ///
    /// Re-recording the same `(media, addon, source_kind)` updates
    /// that row in place instead of duplicating it, and freshness
    /// is monotonic: `updated_at` only ever advances, so a stale
    /// replay cannot make a source look older than a confirmation
    /// already recorded. Alternate sources coexist — recording one
    /// never erases another.
    ///
    /// The pin is not this method's to move: `provenance.locked`
    /// is ignored, a new row lands unlocked, and re-recording the
    /// locked row keeps it locked. Only
    /// [`Self::lock_media_provenance`] /
    /// [`Self::unlock_media_provenance`] change the pin, so a
    /// metadata refresh can neither steal nor drop a user's
    /// fix-match. Attribution for a title not in the library fails
    /// via the foreign key; a mismatched addon-id/source-kind
    /// pairing is [`DbError::InvalidData`] and stores nothing.
    pub fn upsert_media_provenance(&self, provenance: &MediaProvenance) -> Result<()> {
        let addon_id =
            provenance_addon_column(provenance.addon_id.as_deref(), provenance.source_kind)?;
        self.conn.execute(
            "INSERT INTO media_provenance (provider, external_id, addon_id, \
                 source_kind, locked, updated_at) \
             VALUES (?1, ?2, ?3, ?4, 0, ?5) \
             ON CONFLICT (provider, external_id, addon_id, source_kind) \
             DO UPDATE SET updated_at = \
                 MAX(CAST(media_provenance.updated_at AS INTEGER), \
                     excluded.updated_at)",
            params![
                provenance.media_id.provider,
                provenance.media_id.external_id,
                addon_id,
                provenance.source_kind.as_str(),
                provenance.updated_at,
            ],
        )?;
        Ok(())
    }

    /// Pins one recorded source as the title's locked source
    /// (P-2), unpinning whichever source was locked before.
    ///
    /// The unpin and the pin commit in one transaction: a failure
    /// mid-switch rolls both back, so the title is never left with
    /// no pin (or, via the partial unique index, two). Locking a
    /// source that was never recorded returns `false` and leaves
    /// the existing pin untouched, as does an invalid
    /// addon-id/source-kind pairing (an error). Re-locking the
    /// already-pinned source is an idempotent `true`. Locking is
    /// not an attribution confirmation, so no `updated_at` moves.
    pub fn lock_media_provenance(
        &self,
        media_id: &MediaId,
        addon_id: Option<&str>,
        source_kind: MediaProvenanceSourceKind,
    ) -> Result<bool> {
        let addon_id = provenance_addon_column(addon_id, source_kind)?;
        self.transaction(|db| {
            let exists: bool = db.conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM media_provenance \
                 WHERE provider = ?1 AND external_id = ?2 \
                   AND addon_id = ?3 AND source_kind = ?4)",
                params![
                    media_id.provider,
                    media_id.external_id,
                    addon_id,
                    source_kind.as_str()
                ],
                |row| row.get::<_, i64>(0).map(|found| found != 0),
            )?;
            if !exists {
                return Ok(false);
            }
            // Unpin first: the one-locked partial unique index
            // would reject pinning the new source while the old
            // pin still stands. `<> 0` also clears a corrupt
            // non-0/1 flag instead of leaving it pinned-ish.
            db.conn.execute(
                "UPDATE media_provenance SET locked = 0 \
                 WHERE provider = ?1 AND external_id = ?2 \
                   AND locked <> 0 \
                   AND NOT (addon_id = ?3 AND source_kind = ?4)",
                params![
                    media_id.provider,
                    media_id.external_id,
                    addon_id,
                    source_kind.as_str()
                ],
            )?;
            db.conn.execute(
                "UPDATE media_provenance SET locked = 1 \
                 WHERE provider = ?1 AND external_id = ?2 \
                   AND addon_id = ?3 AND source_kind = ?4",
                params![
                    media_id.provider,
                    media_id.external_id,
                    addon_id,
                    source_kind.as_str()
                ],
            )?;
            Ok(true)
        })
    }

    /// Unpins one source. Returns `true` only if that source was
    /// the locked one; unlocking an unpinned or unrecorded source
    /// returns `false` and leaves any existing pin in place. The
    /// attribution row itself is kept — unlocking is not erasing.
    pub fn unlock_media_provenance(
        &self,
        media_id: &MediaId,
        addon_id: Option<&str>,
        source_kind: MediaProvenanceSourceKind,
    ) -> Result<bool> {
        let addon_id = provenance_addon_column(addon_id, source_kind)?;
        let changed = self.conn.execute(
            "UPDATE media_provenance SET locked = 0 \
             WHERE provider = ?1 AND external_id = ?2 \
               AND addon_id = ?3 AND source_kind = ?4 \
               AND locked <> 0",
            params![
                media_id.provider,
                media_id.external_id,
                addon_id,
                source_kind.as_str()
            ],
        )?;
        Ok(changed > 0)
    }

    /// Lists every recorded attribution for a title: the locked
    /// source first, then newest confirmation first (ties broken
    /// by source kind, then addon id, so the order is stable).
    /// A title with no attribution — including one not in the
    /// library — lists empty. Corrupt rows are skipped with a
    /// warning rather than hiding the readable attribution.
    pub fn list_media_provenance(&self, media_id: &MediaId) -> Result<Vec<MediaProvenance>> {
        self.query_media_provenance(
            &format!(
                "SELECT {PROVENANCE_COLUMNS} FROM media_provenance \
                 WHERE provider = ?1 AND external_id = ?2 \
                 ORDER BY locked DESC, updated_at DESC, source_kind, addon_id"
            ),
            params![media_id.provider, media_id.external_id],
        )
    }

    /// Deletes every attribution row one addon supplied, across
    /// all titles and both addon source kinds — the selective
    /// purge for orphaned metadata (P-8). Returns how many rows
    /// were deleted; an unknown addon deletes none. This is an
    /// explicit erasure, so a locked row belonging to the addon
    /// is deleted with the rest, leaving that title unpinned.
    ///
    /// An empty/blank `addon_id` is [`DbError::InvalidData`], not
    /// a purge of the manual/local rows that store `''`.
    pub fn purge_media_provenance_by_addon(&self, addon_id: &str) -> Result<usize> {
        if addon_id.is_empty() || addon_id.trim() != addon_id {
            return Err(DbError::InvalidData(
                "purging media provenance requires a non-empty addon id".into(),
            ));
        }
        let changed = self.conn.execute(
            "DELETE FROM media_provenance WHERE addon_id = ?1",
            params![addon_id],
        )?;
        Ok(changed)
    }

    /// Lists addon attribution whose addon is no longer installed
    /// (P-8): metadata that can still be named and selectively
    /// purged after uninstall, because provenance deliberately
    /// has no foreign key to `installed_extensions`. An installed
    /// but disabled addon is not orphaned, and local/manual rows
    /// never are. Ordered by addon, then title, then source kind.
    /// Corrupt rows are skipped with a warning, as in
    /// [`Self::list_media_provenance`].
    pub fn list_orphaned_media_provenance(&self) -> Result<Vec<MediaProvenance>> {
        self.query_media_provenance(
            &format!(
                "SELECT {PROVENANCE_COLUMNS} FROM media_provenance \
                 WHERE addon_id <> '' \
                   AND NOT EXISTS (SELECT 1 FROM installed_extensions \
                                   WHERE installed_extensions.id = \
                                         media_provenance.addon_id) \
                 ORDER BY addon_id, provider, external_id, source_kind"
            ),
            [],
        )
    }

    fn query_media_provenance(
        &self,
        sql: &str,
        params: impl Params,
    ) -> Result<Vec<MediaProvenance>> {
        let mut stmt = self.conn.prepare(sql)?;
        let mut rows = stmt.query(params)?;
        let mut provenance = Vec::new();
        while let Some(row) = rows.next()? {
            // Corrupt-row isolation (DB-8), as for downloads and
            // extensions: one unreadable row must not hide the
            // rest of a title's attribution.
            match provenance_from_row(row) {
                Ok(record) => provenance.push(record),
                Err(err) => tracing::warn!(%err, "skipping corrupt provenance row"),
            }
        }
        Ok(provenance)
    }

    // ---- Downloads ----------------------------------------------------------

    /// Inserts a download record.
    pub fn insert_download(&self, download: &Download) -> Result<()> {
        self.conn.execute(
            "INSERT INTO downloads (id, profile_id, provider, external_id, \
                 source_url, local_path, status, bytes_total, \
                 bytes_downloaded, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                download.id.to_string(),
                download.profile_id.map(|id| id.to_string()),
                download.media_id.provider,
                download.media_id.external_id,
                download.source_url,
                download.local_path,
                download.status.as_str(),
                download.bytes_total,
                download.bytes_downloaded,
                download.created_at,
                download.updated_at,
            ],
        )?;
        Ok(())
    }

    /// Lists downloads, newest first.
    pub fn list_downloads(&self) -> Result<Vec<Download>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, profile_id, provider, external_id, source_url, \
                    local_path, status, bytes_total, bytes_downloaded, \
                    created_at, updated_at \
             FROM downloads ORDER BY created_at DESC",
        )?;
        let mut rows = stmt.query([])?;
        let mut downloads = Vec::new();
        while let Some(row) = rows.next()? {
            let parsed = (|| -> Result<Download> {
                let id: String = row.get(0)?;
                let profile_id: Option<String> = row.get(1)?;
                let status: String = row.get(6)?;
                Ok(Download {
                    id: parse_uuid(&id)?,
                    profile_id: profile_id.as_deref().map(parse_uuid).transpose()?,
                    media_id: MediaId {
                        provider: row.get(2)?,
                        external_id: row.get(3)?,
                    },
                    source_url: row.get(4)?,
                    local_path: row.get(5)?,
                    status: DownloadStatus::from_db(&status)?,
                    bytes_total: row.get(7)?,
                    bytes_downloaded: row.get(8)?,
                    created_at: row.get(9)?,
                    updated_at: row.get(10)?,
                })
            })();
            match parsed {
                Ok(download) => downloads.push(download),
                Err(err) => tracing::warn!(%err, "skipping corrupt download row"),
            }
        }
        Ok(downloads)
    }

    /// Updates a download's status and progress counters.
    /// Returns `true` if the download exists.
    pub fn update_download_progress(
        &self,
        id: Uuid,
        status: DownloadStatus,
        bytes_downloaded: i64,
        bytes_total: Option<i64>,
        now: i64,
    ) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE downloads SET status = ?2, bytes_downloaded = ?3, \
                 bytes_total = COALESCE(?4, bytes_total), updated_at = ?5 \
             WHERE id = ?1",
            params![
                id.to_string(),
                status.as_str(),
                bytes_downloaded,
                bytes_total,
                now
            ],
        )?;
        Ok(changed > 0)
    }

    /// Deletes a download record (not the file). Returns `true` if removed.
    pub fn delete_download(&self, id: Uuid) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM downloads WHERE id = ?1",
            params![id.to_string()],
        )?;
        Ok(changed > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_700_000_000;

    fn setup() -> (Database, Profile) {
        let db = Database::open_in_memory().unwrap();
        let profile = Profile::new("Alex");
        db.create_profile(&profile, NOW).unwrap();
        (db, profile)
    }

    fn movie(external_id: &str, title: &str) -> MediaItem {
        let mut item = MediaItem::new(MediaId::imdb(external_id).unwrap(), MediaKind::Movie, title);
        item.year = Some(1999);
        item.genres = vec!["Sci-Fi".to_owned()];
        item.rating = Some(8.7);
        item.poster_url = Some("https://example.com/poster.jpg".to_owned());
        item
    }

    #[test]
    fn media_item_upsert_round_trip_and_update() {
        let (db, _profile) = setup();
        let mut item = movie("tt0133093", "The Matrix");
        db.upsert_media_item(&item, NOW).unwrap();
        assert_eq!(db.get_media_item(&item.id).unwrap(), Some(item.clone()));

        item.title = "The Matrix (Remastered)".to_owned();
        item.genres.push("Action".to_owned());
        db.upsert_media_item(&item, NOW + 10).unwrap();
        let fetched = db.get_media_item(&item.id).unwrap().unwrap();
        assert_eq!(fetched.title, "The Matrix (Remastered)");
        assert_eq!(fetched.genres.len(), 2);

        assert!(db
            .get_media_item(&MediaId::imdb("tt0000000").unwrap())
            .unwrap()
            .is_none());
    }

    #[test]
    fn favorite_for_missing_media_fails_fk() {
        let (db, profile) = setup();
        let missing = MediaId::imdb("tt9999999").unwrap();
        let err = db.add_favorite(profile.id, &missing, NOW).unwrap_err();
        assert!(
            matches!(err, DbError::Sqlite(_)),
            "expected FK violation, got {err:?}"
        );
        // And for a missing profile.
        let item = movie("tt0133093", "The Matrix");
        db.upsert_media_item(&item, NOW).unwrap();
        assert!(db.add_favorite(Uuid::new_v4(), &item.id, NOW).is_err());
    }

    #[test]
    fn favorites_crud_and_ordering() {
        let (db, profile) = setup();
        let a = movie("tt0133093", "The Matrix");
        let b = movie("tt0068646", "The Godfather");
        db.upsert_media_item(&a, NOW).unwrap();
        db.upsert_media_item(&b, NOW).unwrap();

        assert!(db.add_favorite(profile.id, &a.id, NOW).unwrap());
        assert!(!db.add_favorite(profile.id, &a.id, NOW + 1).unwrap()); // dedupe
        assert!(db.add_favorite(profile.id, &b.id, NOW + 2).unwrap());
        assert!(db.is_favorite(profile.id, &a.id).unwrap());

        let favorites = db.list_favorites(profile.id).unwrap();
        assert_eq!(favorites.len(), 2);
        assert_eq!(favorites[0].title, "The Godfather"); // newest first
        assert_eq!(favorites[1].title, "The Matrix");

        assert!(db.remove_favorite(profile.id, &a.id).unwrap());
        assert!(!db.remove_favorite(profile.id, &a.id).unwrap());
        assert!(!db.is_favorite(profile.id, &a.id).unwrap());
    }

    #[test]
    fn playback_progress_round_trip_movie_and_episode() {
        let (db, profile) = setup();
        let item = movie("tt0133093", "The Matrix");
        db.upsert_media_item(&item, NOW).unwrap();

        let progress = WatchProgress::new(1800.0, 8160.0).unwrap();
        db.save_playback_progress(profile.id, &item.id, None, progress, NOW)
            .unwrap();
        // Saving again replaces rather than duplicating (unique constraint).
        let later = WatchProgress::new(3600.0, 8160.0).unwrap();
        db.save_playback_progress(profile.id, &item.id, None, later, NOW + 60)
            .unwrap();
        let record = db
            .get_playback_progress(profile.id, &item.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(record.progress, later);
        assert_eq!(record.episode, None);
        assert_eq!(record.updated_at, NOW + 60);

        // Episode progress is a separate row from the series-level row.
        db.save_playback_progress(
            profile.id,
            &item.id,
            Some((1, 2)),
            WatchProgress::new(600.0, 3000.0).unwrap(),
            NOW + 120,
        )
        .unwrap();
        let ep = db
            .get_playback_progress(profile.id, &item.id, Some((1, 2)))
            .unwrap()
            .unwrap();
        assert_eq!(ep.episode, Some((1, 2)));
        assert_eq!(
            db.get_playback_progress(profile.id, &item.id, None)
                .unwrap()
                .unwrap()
                .progress,
            later
        );

        assert!(db
            .clear_playback_progress(profile.id, &item.id, None)
            .unwrap());
        assert!(db
            .get_playback_progress(profile.id, &item.id, None)
            .unwrap()
            .is_none());
    }

    #[test]
    fn progress_writes_never_regress_resume_or_ordering() {
        // H-3: regressed fallback attempt (1200 -> error at 5),
        // wrong-cut finished clamp (3000/3600 -> 1800/1800), and
        // stale-timestamp writers must not clobber the saved
        // resume point or CW ordering. Intentional restart past
        // the resume floor and rewatch-over-finished still apply.
        let (db, profile) = setup();
        let item = movie("tt0133093", "The Matrix");
        db.upsert_media_item(&item, NOW).unwrap();
        let save = |position: f64, duration: f64, at: i64| {
            db.save_playback_progress(
                profile.id,
                &item.id,
                None,
                WatchProgress::new(position, duration).unwrap(),
                at,
            )
            .unwrap()
        };
        let saved = || {
            db.get_playback_progress(profile.id, &item.id, None)
                .unwrap()
                .unwrap()
        };

        save(1200.0, 3600.0, NOW);
        // Regressed attempt errors at 5 s with a fresh timestamp.
        save(5.0, 3600.0, NOW + 60);
        assert_eq!(saved().progress.position_secs, 1200.0);
        assert_eq!(saved().updated_at, NOW);
        // Zero write likewise.
        save(0.0, 3600.0, NOW + 61);
        assert_eq!(saved().progress.position_secs, 1200.0);
        // Stale writer (older timestamp) cannot rewind either.
        save(600.0, 3600.0, NOW - 1000);
        assert_eq!(saved().progress.position_secs, 1200.0);
        assert_eq!(saved().updated_at, NOW);
        // Continue Watching still resumes at 1200.
        let cw = db.continue_watching(profile.id, 10).unwrap();
        assert_eq!(cw.len(), 1);
        assert_eq!(cw[0].progress.position_secs, 1200.0);

        // Wrong cut: resume past the probed duration clamping
        // into finished is suppressed, no history fabricated.
        save(3000.0, 3600.0, NOW + 120);
        save(1800.0, 1800.0, NOW + 180);
        assert_eq!(saved().progress.position_secs, 3000.0);
        assert!(!saved().progress.is_finished());
        assert_eq!(history_count(&db, profile.id), 0);

        // Intentional restart past the resume floor applies.
        save(120.0, 3600.0, NOW + 240);
        assert_eq!(saved().progress.position_secs, 120.0);
        // Genuine finish, then rewatch unfinished over finished.
        save(3600.0, 3600.0, NOW + 300);
        assert!(saved().progress.is_finished());
        save(600.0, 3600.0, NOW + 360);
        assert_eq!(saved().progress.position_secs, 600.0);
        assert!(!saved().progress.is_finished());

        // Predicate shape, directly.
        assert!(progress_write_regresses(
            WatchProgress::new(1200.0, 3600.0).unwrap(),
            WatchProgress::new(5.0, 3600.0).unwrap()
        ));
        assert!(!progress_write_regresses(
            WatchProgress::new(1200.0, 3600.0).unwrap(),
            WatchProgress::new(120.0, 3600.0).unwrap()
        ));
        assert!(progress_write_regresses(
            WatchProgress::new(3000.0, 3600.0).unwrap(),
            WatchProgress::new(1800.0, 1800.0).unwrap()
        ));
    }

    #[test]
    fn progress_checkpoint_overwrites_wrong_typed_corrupt_row() {
        // Crash/corruption safety: a wrong-typed stored row (text
        // where REAL/INTEGER belong — SQLite affinity keeps it)
        // must not wedge every later checkpoint for that title
        // into a permanent retry loop. The corrupt row is not a
        // state to preserve: the next save overwrites it and
        // Continue Watching / exact resume work again.
        let (db, profile) = setup();
        let item = movie("tt0133093", "The Matrix");
        db.upsert_media_item(&item, NOW).unwrap();
        db.save_playback_progress(
            profile.id,
            &item.id,
            None,
            WatchProgress::new(1200.0, 3600.0).unwrap(),
            NOW,
        )
        .unwrap();
        db.conn
            .execute(
                "UPDATE playback_progress SET position_secs = 'garbage', \
                        duration_secs = 'garbage', updated_at = 'garbage'",
                [],
            )
            .unwrap();

        db.save_playback_progress(
            profile.id,
            &item.id,
            None,
            WatchProgress::new(1234.567, 3600.0).unwrap(),
            NOW + 60,
        )
        .unwrap();
        let saved = db
            .get_playback_progress(profile.id, &item.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(saved.progress.position_secs, 1234.567);
        assert_eq!(saved.progress.resume_position_secs(), Some(1234.567));
        assert_eq!(saved.updated_at, NOW + 60);
        let cw = db.continue_watching(profile.id, 10).unwrap();
        assert_eq!(cw.len(), 1);
        assert_eq!(cw[0].progress.position_secs, 1234.567);
    }

    #[test]
    fn continue_watching_ordering_and_finished_exclusion() {
        let (db, profile) = setup();
        let older = movie("tt0000001", "Older");
        let newer = movie("tt0000002", "Newer");
        let finished = movie("tt0000003", "Finished");
        let unstarted = movie("tt0000004", "Unstarted");
        for item in [&older, &newer, &finished, &unstarted] {
            db.upsert_media_item(item, NOW).unwrap();
        }
        let half = WatchProgress::new(1800.0, 3600.0).unwrap();
        db.save_playback_progress(profile.id, &older.id, None, half, NOW)
            .unwrap();
        db.save_playback_progress(profile.id, &newer.id, None, half, NOW + 100)
            .unwrap();
        // 97% watched: finished, must be excluded despite being newest.
        db.save_playback_progress(
            profile.id,
            &finished.id,
            None,
            WatchProgress::new(3492.0, 3600.0).unwrap(),
            NOW + 200,
        )
        .unwrap();
        db.save_playback_progress(
            profile.id,
            &unstarted.id,
            None,
            WatchProgress::new(0.0, 3600.0).unwrap(),
            NOW + 300,
        )
        .unwrap();

        let items = db.continue_watching(profile.id, 10).unwrap();
        let titles: Vec<&str> = items.iter().map(|i| i.media.title.as_str()).collect();
        assert_eq!(titles, ["Newer", "Older"]);

        // Limit is honored.
        let limited = db.continue_watching(profile.id, 1).unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].media.title, "Newer");
        assert!(db.continue_watching(profile.id, 0).unwrap().is_empty());
    }

    #[test]
    fn continue_watching_finished_filter_matches_core_clamp() {
        // SQL finished filtering must equal WatchProgress::is_finished
        // (remaining-time clamp), not flat 95%: at each duration, one
        // row just outside the threshold stays, one exactly on it goes.
        let (db, profile) = setup();
        // (duration, unfinished position, finished position)
        let cases = [
            (20.0, 17.0, 18.0),          // 20 s: 2 s proportional floor (LIB-3)
            (300.0, 269.0, 270.0),       // 5 min: 30 s floor (90% = finished)
            (600.0, 569.0, 570.0),       // 10 min: 30 s
            (2400.0, 2279.0, 2280.0),    // 40 min: 120 s
            (10800.0, 10619.0, 10620.0), // 3 h: 180 s ceiling
        ];
        let mut expected_unfinished = Vec::new();
        for (i, (duration, unfinished_pos, finished_pos)) in cases.iter().enumerate() {
            for (j, position) in [unfinished_pos, finished_pos].iter().enumerate() {
                let item = movie(
                    &format!("tt{i}{j}00000"),
                    &format!("dur{duration} pos{position}"),
                );
                db.upsert_media_item(&item, NOW).unwrap();
                let progress = WatchProgress::new(**position, *duration).unwrap();
                assert_eq!(progress.is_finished(), j == 1, "core: {item:?}");
                db.save_playback_progress(
                    profile.id,
                    &item.id,
                    None,
                    progress,
                    NOW + (i * 2 + j) as i64,
                )
                .unwrap();
                if j == 0 {
                    expected_unfinished.push(item.title.clone());
                }
            }
        }
        // The flat-95% divergences, explicitly: 96.7% of 3 h watched
        // (360 s left) is unfinished under the clamp.
        let long = movie("tt9999999", "Long film 96.7%");
        db.upsert_media_item(&long, NOW).unwrap();
        db.save_playback_progress(
            profile.id,
            &long.id,
            None,
            WatchProgress::new(10440.0, 10800.0).unwrap(),
            NOW + 100,
        )
        .unwrap();
        expected_unfinished.push(long.title.clone());

        // LIB-3 explicitly: 5 s into a 20 s clip is in progress
        // under core (2 s threshold); a flat 30 s floor in SQL
        // would wrongly exclude it as finished.
        let short = movie("tt8888888", "Short clip 5s of 20s");
        db.upsert_media_item(&short, NOW).unwrap();
        let short_progress = WatchProgress::new(5.0, 20.0).unwrap();
        assert!(!short_progress.is_finished(), "core: {short:?}");
        db.save_playback_progress(profile.id, &short.id, None, short_progress, NOW + 101)
            .unwrap();
        expected_unfinished.push(short.title.clone());

        let mut titles: Vec<String> = db
            .continue_watching(profile.id, 50)
            .unwrap()
            .into_iter()
            .map(|item| item.media.title)
            .collect();
        titles.sort();
        expected_unfinished.sort();
        assert_eq!(titles, expected_unfinished);
    }

    #[test]
    fn list_all_playback_progress_is_raw_newest_first() {
        let (db, profile) = setup();
        let other = Profile::new("Other");
        db.create_profile(&other, NOW).unwrap();
        let finished = movie("tt0000011", "Finished");
        let unfinished = movie("tt0000012", "Unfinished");
        let unstarted = movie("tt0000013", "Unstarted");
        let unknown = movie("tt0000014", "Unknown duration");
        for item in [&finished, &unfinished, &unstarted, &unknown] {
            db.upsert_media_item(item, NOW).unwrap();
        }
        // Finished under the clamp (30 s left of 5 min).
        db.save_playback_progress(
            profile.id,
            &finished.id,
            None,
            WatchProgress::new(270.0, 300.0).unwrap(),
            NOW,
        )
        .unwrap();
        db.save_playback_progress(
            profile.id,
            &unfinished.id,
            Some((1, 2)),
            WatchProgress::new(600.0, 2400.0).unwrap(),
            NOW + 10,
        )
        .unwrap();
        db.save_playback_progress(
            profile.id,
            &unstarted.id,
            None,
            WatchProgress::new(0.0, 3600.0).unwrap(),
            NOW + 20,
        )
        .unwrap();
        db.save_playback_progress(
            profile.id,
            &unknown.id,
            None,
            WatchProgress::new(600.0, 0.0).unwrap(),
            NOW + 30,
        )
        .unwrap();
        // Another profile's progress never leaks in.
        db.save_playback_progress(
            other.id,
            &finished.id,
            None,
            WatchProgress::new(10.0, 300.0).unwrap(),
            NOW + 40,
        )
        .unwrap();
        // Dismissal hides the CW card but not the raw record.
        db.dismiss_continue_watching(profile.id, &unfinished.id, Some((1, 2)), 600.0, NOW + 50)
            .unwrap();
        assert!(db.continue_watching(profile.id, 10).unwrap().is_empty());

        let entries = db.list_all_playback_progress(profile.id).unwrap();
        let titles: Vec<&str> = entries.iter().map(|e| e.media.title.as_str()).collect();
        assert_eq!(
            titles,
            ["Unknown duration", "Unstarted", "Unfinished", "Finished"]
        );
        assert_eq!(entries[2].episode, Some((1, 2)));
        assert_eq!(entries[2].updated_at, NOW + 10);
        // Watched/unfinished derivation via the core clamp.
        let watched: Vec<&str> = entries
            .iter()
            .filter(|e| e.progress.is_finished())
            .map(|e| e.media.title.as_str())
            .collect();
        assert_eq!(watched, ["Finished"]);
        let in_progress: Vec<&str> = entries
            .iter()
            .filter(|e| e.progress.is_in_progress())
            .map(|e| e.media.title.as_str())
            .collect();
        assert_eq!(in_progress, ["Unknown duration", "Unfinished"]);
        assert!(db
            .list_all_playback_progress(Uuid::new_v4())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn requested_id_key_survives_differing_metadata_alias() {
        // ID-alias model: meta requested as imdb:tt0133093 returns
        // tmdb:movie:603. Favorite + progress keyed by the requested
        // ID must survive, including a re-fetch whose alias differs
        // again; no row is ever keyed by an alias.
        let (db, profile) = setup();
        let requested = MediaId::imdb("tt0133093").unwrap();
        let alias = MediaId::new("tmdb", "movie:603").unwrap();
        let returned = MediaItem::new(alias.clone(), MediaKind::Movie, "The Matrix");

        let identity = db
            .upsert_media_item_for_request(&requested, &returned, NOW)
            .unwrap();
        assert!(identity.is_aliased());
        assert_eq!(identity.library_id(), &requested);
        assert_eq!(identity.alias_id(), Some(&alias));
        assert_eq!(
            db.get_media_item(&requested).unwrap().unwrap().title,
            "The Matrix"
        );
        assert!(db.get_media_item(&alias).unwrap().is_none());

        assert!(db.add_favorite(profile.id, &requested, NOW).unwrap());
        let progress = WatchProgress::new(1800.0, 8160.0).unwrap();
        db.save_playback_progress(profile.id, &requested, None, progress, NOW)
            .unwrap();

        // Re-fetch: updated metadata, yet another claimed ID.
        let alias2 = MediaId::new("tmdb", "movie:999").unwrap();
        let mut returned2 = MediaItem::new(alias2.clone(), MediaKind::Movie, "The Matrix (1999)");
        returned2.year = Some(1999);
        let identity2 = db
            .upsert_media_item_for_request(&requested, &returned2, NOW + 60)
            .unwrap();
        assert_eq!(identity2.alias_id(), Some(&alias2));
        assert!(db.get_media_item(&alias2).unwrap().is_none());

        // Library state is untouched and still keyed by requested ID,
        // now showing the refreshed metadata.
        assert!(db.is_favorite(profile.id, &requested).unwrap());
        let favorites = db.list_favorites(profile.id).unwrap();
        assert_eq!(favorites.len(), 1);
        assert_eq!(favorites[0].id, requested);
        assert_eq!(favorites[0].title, "The Matrix (1999)");
        assert_eq!(
            db.get_playback_progress(profile.id, &requested, None)
                .unwrap()
                .unwrap()
                .progress,
            progress
        );
        let all = db.list_all_playback_progress(profile.id).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].media.id, requested);
        let cw = db.continue_watching(profile.id, 10).unwrap();
        assert_eq!(cw.len(), 1);
        assert_eq!(cw[0].media.id, requested);

        // An agreeing response is not an alias.
        let agreeing = MediaItem::new(requested.clone(), MediaKind::Movie, "The Matrix");
        let identity3 = db
            .upsert_media_item_for_request(&requested, &agreeing, NOW + 120)
            .unwrap();
        assert!(!identity3.is_aliased());
    }

    #[test]
    fn seasons_and_episodes_round_trip() {
        let (db, _profile) = setup();
        let mut series = MediaItem::new(
            MediaId::imdb("tt0903747").unwrap(),
            MediaKind::Series,
            "Breaking Bad",
        );
        series.year = Some(2008);
        db.upsert_media_item(&series, NOW).unwrap();

        let mut season = Season::new(series.id.clone(), 1);
        season.title = Some("Season 1".to_owned());
        db.upsert_season(&season).unwrap();

        let mut ep1 = Episode::new(series.id.clone(), 1, 1, "Pilot");
        ep1.runtime_secs = Some(3480);
        db.upsert_episode(&ep1).unwrap();
        // Episode in a season that was never upserted: stub is created.
        let ep2 = Episode::new(series.id.clone(), 2, 1, "Seven Thirty-Seven");
        db.upsert_episode(&ep2).unwrap();

        let seasons = db.list_seasons(&series.id).unwrap();
        assert_eq!(seasons.len(), 2);
        assert_eq!(seasons[0].title.as_deref(), Some("Season 1"));

        let episodes = db.list_episodes(&series.id).unwrap();
        assert_eq!(episodes.len(), 2);
        assert_eq!(episodes[0], ep1);
        assert_eq!(episodes[1].title, "Seven Thirty-Seven");
    }

    #[test]
    fn collections_crud() {
        let (db, profile) = setup();
        let a = movie("tt0133093", "The Matrix");
        let b = movie("tt0068646", "The Godfather");
        db.upsert_media_item(&a, NOW).unwrap();
        db.upsert_media_item(&b, NOW).unwrap();

        let mut collection = Collection::new(profile.id, "Watchlist");
        collection.add_item(a.id.clone());
        db.create_collection(&collection, NOW).unwrap();

        // Duplicate name for the same profile violates UNIQUE.
        let dupe = Collection::new(profile.id, "Watchlist");
        assert!(db.create_collection(&dupe, NOW).is_err());

        assert!(db
            .add_collection_item(collection.id, &b.id, NOW + 1)
            .unwrap());
        assert!(!db
            .add_collection_item(collection.id, &b.id, NOW + 2)
            .unwrap());

        let fetched = db.get_collection(collection.id).unwrap().unwrap();
        assert_eq!(fetched.item_ids, [a.id.clone(), b.id.clone()]);
        let items = db.list_collection_items(collection.id).unwrap();
        assert_eq!(items[0].title, "The Matrix");
        assert_eq!(items[1].title, "The Godfather");

        let listed = db.list_collections(profile.id).unwrap();
        assert_eq!(listed.len(), 1);

        let mut renamed = fetched.clone();
        renamed.name = "Favorites+".to_owned();
        assert!(db.update_collection(&renamed, NOW + 3).unwrap());
        assert_eq!(
            db.get_collection(collection.id).unwrap().unwrap().name,
            "Favorites+"
        );

        assert!(db.remove_collection_item(collection.id, &a.id).unwrap());
        assert_eq!(db.list_collection_items(collection.id).unwrap().len(), 1);

        assert!(db.delete_collection(collection.id).unwrap());
        assert!(db.get_collection(collection.id).unwrap().is_none());
        // Media items survive collection deletion.
        assert!(db.get_media_item(&b.id).unwrap().is_some());
    }

    fn fav_rules() -> lighthouse_core::SmartCollectionRules {
        lighthouse_core::SmartCollectionRules::new(
            lighthouse_core::MatchMode::All,
            vec![lighthouse_core::SmartRule::Favorite { value: true }],
        )
    }

    #[test]
    fn manual_collection_names_allow_legitimate_bidi_marks_not_spoofing() {
        // I-10: the manual write path must match core's narrowed
        // ban (980c09e). ZWNJ/ZWJ are meaning-bearing in
        // Persian/Arabic-script spelling and ALM/LRM/RLM/WJ fix
        // punctuation placement, so they pass verbatim; only
        // embeddings/overrides, isolates, and ZWSP/BOM are banned.
        let (db, profile) = setup();
        let persian = "فیلم\u{200c}های من"; // فیلم + ZWNJ + های من
        let created = Collection::new(profile.id, persian);
        db.create_collection(&created, NOW).unwrap();
        assert_eq!(
            db.get_collection(created.id).unwrap().unwrap().name,
            persian
        );
        for name in [
            "a\u{200d}b",         // ZERO WIDTH JOINER
            "\u{061c}فيلم",       // ARABIC LETTER MARK
            "فيلم\u{200f}!",      // RIGHT-TO-LEFT MARK
            "Watch\u{200e} list", // LEFT-TO-RIGHT MARK
            "Watch\u{2060}list",  // WORD JOINER
        ] {
            let coll = Collection::new(profile.id, name);
            db.create_collection(&coll, NOW).unwrap();
            assert_eq!(
                db.get_collection(coll.id).unwrap().unwrap().name,
                name,
                "{name:?} must be stored verbatim"
            );
        }
        // Rename onto a mark-bearing name is likewise allowed.
        let mut renamed = created.clone();
        renamed.name = "فیلم\u{200c}های\u{200f} من".to_owned();
        assert!(db.update_collection(&renamed, NOW + 1).unwrap());
        assert_eq!(
            db.get_collection(created.id).unwrap().unwrap().name,
            renamed.name
        );
        // Embeddings/overrides, isolates, and purely invisible
        // ZWSP/BOM stay rejected on create and rename.
        for c in [
            '\u{200b}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}',
            '\u{2067}', '\u{2068}', '\u{2069}', '\u{feff}',
        ] {
            let bad = format!("Evil{c}name");
            assert!(
                matches!(
                    db.create_collection(&Collection::new(profile.id, bad.clone()), NOW),
                    Err(DbError::Validation(_))
                ),
                "U+{:04X} must be rejected on create",
                c as u32
            );
            let mut spoofed = created.clone();
            spoofed.name = bad;
            assert!(
                matches!(
                    db.update_collection(&spoofed, NOW + 2),
                    Err(DbError::Validation(_))
                ),
                "U+{:04X} must be rejected on rename",
                c as u32
            );
        }
        assert_eq!(
            db.get_collection(created.id).unwrap().unwrap().name,
            renamed.name
        );
    }

    #[test]
    fn create_and_update_enforce_canonical_cross_kind_names() {
        let (db, profile) = setup();
        let smart = db
            .create_smart_collection(profile.id, "Smart Picks", &fav_rules(), NOW)
            .unwrap();
        // A manual id must not shadow the smart collection's id.
        let mut shadow = Collection::new(profile.id, "Shadow");
        shadow.id = smart.id;
        assert!(matches!(
            db.create_collection(&shadow, NOW),
            Err(DbError::Validation(_))
        ));
        // Cross-kind uniqueness vs smart, case/whitespace-insensitive.
        for dup in ["Smart Picks", " smart   picks ", "SMART PICKS"] {
            let err = db
                .create_collection(&Collection::new(profile.id, dup), NOW)
                .unwrap_err();
            assert!(matches!(err, DbError::Validation(_)), "{dup:?}: {err}");
            assert!(!err.to_string().contains("sqlite"), "{err}");
        }
        // Stored canonical: name trimmed/collapsed, description trimmed.
        let mut created = Collection::new(profile.id, "  My   Picks\t");
        created.description = Some("  hello  ".to_owned());
        db.create_collection(&created, NOW).unwrap();
        let stored = db.get_collection(created.id).unwrap().unwrap();
        assert_eq!(stored.name, "My Picks");
        assert_eq!(stored.description.as_deref(), Some("hello"));
        // Case-insensitive duplicate vs another manual collection.
        assert!(matches!(
            db.create_collection(&Collection::new(profile.id, "my picks"), NOW),
            Err(DbError::Validation(_))
        ));
        // Overlong, empty, control, and bidi-override names rejected;
        // overlong/control descriptions too. Nothing is stored.
        for bad in [
            "x".repeat(81),
            "x".repeat(100_000),
            "   ".to_owned(),
            "bad\u{7}name".to_owned(),
            "\u{202e}evil\nname".to_owned(),
        ] {
            assert!(
                matches!(
                    db.create_collection(&Collection::new(profile.id, bad.clone()), NOW),
                    Err(DbError::Validation(_))
                ),
                "{bad:?}"
            );
        }
        for bad_desc in ["x".repeat(501), "bad\u{7}desc".to_owned()] {
            let mut coll = Collection::new(profile.id, "Desc");
            coll.description = Some(bad_desc);
            assert!(matches!(
                db.create_collection(&coll, NOW),
                Err(DbError::Validation(_))
            ));
        }
        assert_eq!(db.list_collections(profile.id).unwrap().len(), 1);
        // Whitespace-only description canonicalizes to None.
        let mut no_desc = Collection::new(profile.id, "No Desc");
        no_desc.description = Some("   ".to_owned());
        db.create_collection(&no_desc, NOW).unwrap();
        assert_eq!(
            db.get_collection(no_desc.id).unwrap().unwrap().description,
            None
        );

        // Update: cannot rename onto the smart or the other manual
        // collection; the stored row is untouched by the failures.
        for dup in [" smart picks", "NO DESC"] {
            let mut renamed = stored.clone();
            renamed.name = dup.to_owned();
            assert!(matches!(
                db.update_collection(&renamed, NOW + 1),
                Err(DbError::Validation(_))
            ));
        }
        assert_eq!(
            db.get_collection(created.id).unwrap().unwrap().name,
            "My Picks"
        );
        // Re-casing its own name is fine, stored canonical.
        let mut renamed = stored.clone();
        renamed.name = "  MY   PICKS ".to_owned();
        assert!(db.update_collection(&renamed, NOW + 1).unwrap());
        assert_eq!(
            db.get_collection(created.id).unwrap().unwrap().name,
            "MY PICKS"
        );
        // A claimed owner different from the stored owner is a typed
        // error, never a silent move (or silent no-op).
        let other = Profile::new("Other");
        db.create_profile(&other, NOW).unwrap();
        let mut moved = stored.clone();
        moved.profile_id = other.id;
        assert!(matches!(
            db.update_collection(&moved, NOW + 2),
            Err(DbError::Validation(_))
        ));
        // Nonexistent id: valid input reports false, invalid input
        // still fails validation first (mirrors smart update).
        let ghost = Collection::new(profile.id, "Ghost");
        assert!(!db.update_collection(&ghost, NOW).unwrap());
        let ghost_bad = Collection::new(profile.id, "  ");
        assert!(matches!(
            db.update_collection(&ghost_bad, NOW),
            Err(DbError::Validation(_))
        ));
        // Uniqueness is per profile: another profile may reuse a name.
        db.create_collection(&Collection::new(other.id, "My Picks"), NOW)
            .unwrap();
        // Uniqueness folding is Unicode, not ASCII-only.
        db.create_collection(&Collection::new(profile.id, "Café"), NOW)
            .unwrap();
        assert!(matches!(
            db.create_collection(&Collection::new(profile.id, "CAFÉ"), NOW),
            Err(DbError::Validation(_))
        ));
        // Legacy rows participate by canonical key: a padded legacy
        // smart name blocks the clean manual name, and a legacy
        // cross-kind duplicate blocks even re-casing the manual
        // collection's own name until one side is renamed away.
        db.connection()
            .execute(
                "INSERT INTO smart_collections \
                     (id, profile_id, name, rules_json, created_at, updated_at) \
                 VALUES (?1, ?2, '  Legacy  ', ?3, ?4, ?4), \
                        (?5, ?2, 'Legacy Dup', ?3, ?4, ?4)",
                params![
                    Uuid::new_v4().to_string(),
                    profile.id.to_string(),
                    r#"{"version":1,"match_mode":"all","rules":[{"type":"favorite","value":true}]}"#,
                    NOW,
                    Uuid::new_v4().to_string(),
                ],
            )
            .unwrap();
        assert!(matches!(
            db.create_collection(&Collection::new(profile.id, "legacy"), NOW),
            Err(DbError::Validation(_))
        ));
        let legacy_dup = Collection::new(profile.id, "Legacy Dup");
        db.connection()
            .execute(
                "INSERT INTO collections \
                     (id, profile_id, name, description, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, NULL, ?4, ?4)",
                params![
                    legacy_dup.id.to_string(),
                    profile.id.to_string(),
                    legacy_dup.name,
                    NOW,
                ],
            )
            .unwrap();
        let mut recased = legacy_dup.clone();
        recased.name = "LEGACY DUP".to_owned();
        assert!(matches!(
            db.update_collection(&recased, NOW + 3),
            Err(DbError::Validation(_))
        ));
        let mut renamed_away = legacy_dup.clone();
        renamed_away.name = "Legacy Manual".to_owned();
        assert!(db.update_collection(&renamed_away, NOW + 3).unwrap());
    }

    #[test]
    fn create_enforces_caps_and_typed_referential_errors() {
        let (db, profile) = setup();
        let a = movie("tt0133093", "The Matrix");
        db.upsert_media_item(&a, NOW).unwrap();

        // Nonexistent profile: typed error, not a raw FK failure.
        let err = db
            .create_collection(&Collection::new(Uuid::new_v4(), "Nope"), NOW)
            .unwrap_err();
        assert!(matches!(err, DbError::Validation(_)), "{err}");
        assert!(!err.to_string().contains("sqlite"), "{err}");

        // Duplicate id, duplicate items, invalid item, and a member
        // that does not exist: all typed, all rolled back whole.
        let mut coll = Collection::new(profile.id, "Watchlist");
        coll.add_item(a.id.clone());
        db.create_collection(&coll, NOW).unwrap();
        let mut same_id = Collection::new(profile.id, "Other Name");
        same_id.id = coll.id;
        let err = db.create_collection(&same_id, NOW).unwrap_err();
        assert!(matches!(err, DbError::Validation(_)), "{err}");
        assert!(!err.to_string().contains("sqlite"), "{err}");

        let mut dup_items = Collection::new(profile.id, "Dup Items");
        dup_items.item_ids = vec![a.id.clone(), a.id.clone()];
        assert!(matches!(
            db.create_collection(&dup_items, NOW),
            Err(DbError::Validation(_))
        ));
        assert!(db.get_collection(dup_items.id).unwrap().is_none());

        let mut bad_item = Collection::new(profile.id, "Bad Item");
        bad_item.item_ids = vec![MediaId {
            provider: String::new(),
            external_id: String::new(),
        }];
        assert!(matches!(
            db.create_collection(&bad_item, NOW),
            Err(DbError::Validation(_))
        ));
        assert!(db.get_collection(bad_item.id).unwrap().is_none());

        let mut ghost_item = Collection::new(profile.id, "Ghost Item");
        ghost_item.item_ids = vec![a.id.clone(), MediaId::imdb("tt9999999").unwrap()];
        let err = db.create_collection(&ghost_item, NOW).unwrap_err();
        assert!(matches!(err, DbError::Validation(_)), "{err}");
        assert!(!err.to_string().contains("sqlite"), "{err}");
        assert!(db.get_collection(ghost_item.id).unwrap().is_none());

        // Item cap: one past MAX_COLLECTION_ITEMS is rejected before
        // any row is written.
        let mut over = Collection::new(profile.id, "Over Cap");
        over.item_ids = (0..=lighthouse_core::MAX_COLLECTION_ITEMS)
            .map(|i| MediaId {
                provider: "imdb".to_owned(),
                external_id: format!("tt{i:07}"),
            })
            .collect();
        assert!(matches!(
            db.create_collection(&over, NOW),
            Err(DbError::Validation(_))
        ));
        assert!(db.get_collection(over.id).unwrap().is_none());

        // Per-profile cap: fill to MAX_EXPORT_COLLECTIONS directly
        // (legacy/imported rows count too; "Watchlist" is one of
        // them), then one more create is rejected — but renaming an
        // existing collection at the cap still works.
        for index in 1..lighthouse_core::MAX_EXPORT_COLLECTIONS {
            db.connection()
                .execute(
                    "INSERT INTO collections \
                         (id, profile_id, name, description, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, NULL, ?4, ?4)",
                    params![
                        Uuid::new_v4().to_string(),
                        profile.id.to_string(),
                        format!("Cap {index}"),
                        NOW,
                    ],
                )
                .unwrap();
        }
        let err = db
            .create_collection(&Collection::new(profile.id, "One more"), NOW)
            .unwrap_err();
        assert!(matches!(err, DbError::Validation(_)), "{err}");
        let mut renamed = coll.clone();
        renamed.name = "Renamed At Cap".to_owned();
        assert!(db.update_collection(&renamed, NOW + 1).unwrap());
    }

    #[test]
    fn add_collection_item_enforces_item_cap_and_typed_errors() {
        let (db, profile) = setup();
        // Seed MAX_COLLECTION_ITEMS media rows, then create a
        // collection holding exactly the cap through the API.
        db.connection()
            .execute_batch(&format!(
                "WITH RECURSIVE seq(i) AS ( \
                     SELECT 0 UNION ALL SELECT i + 1 FROM seq \
                     WHERE i + 1 < {max} \
                 ) \
                 INSERT INTO media_items \
                     (provider, external_id, kind, title, created_at, updated_at) \
                 SELECT 'imdb', printf('tt%07d', i), 'movie', 'T', {NOW}, {NOW} \
                 FROM seq",
                max = lighthouse_core::MAX_COLLECTION_ITEMS,
            ))
            .unwrap();
        let mut full = Collection::new(profile.id, "Full");
        full.item_ids = (0..lighthouse_core::MAX_COLLECTION_ITEMS)
            .map(|i| MediaId {
                provider: "imdb".to_owned(),
                external_id: format!("tt{i:07}"),
            })
            .collect();
        db.create_collection(&full, NOW).unwrap();

        // One more distinct item past the cap: typed rejection.
        let extra = movie("tt9999998", "Extra");
        db.upsert_media_item(&extra, NOW).unwrap();
        let err = db
            .add_collection_item(full.id, &extra.id, NOW + 1)
            .unwrap_err();
        assert!(matches!(err, DbError::Validation(_)), "{err}");
        assert!(!err.to_string().contains("sqlite"), "{err}");
        // Re-adding an existing member at the cap stays idempotent.
        assert!(!db
            .add_collection_item(full.id, &full.item_ids[0], NOW + 1)
            .unwrap());

        // Nonexistent collection / media / invalid id: typed errors,
        // never raw FK text.
        for (collection_id, media_id) in [
            (Uuid::new_v4(), extra.id.clone()),
            (full.id, MediaId::imdb("tt9999997").unwrap()),
            (
                full.id,
                MediaId {
                    provider: String::new(),
                    external_id: String::new(),
                },
            ),
        ] {
            let err = db
                .add_collection_item(collection_id, &media_id, NOW + 1)
                .unwrap_err();
            assert!(matches!(err, DbError::Validation(_)), "{err}");
            assert!(!err.to_string().contains("sqlite"), "{err}");
        }
    }

    #[test]
    fn add_collection_item_survives_max_stored_position() {
        let (db, profile) = setup();
        let a = movie("tt0133093", "The Matrix");
        let b = movie("tt0068646", "The Godfather");
        db.upsert_media_item(&a, NOW).unwrap();
        db.upsert_media_item(&b, NOW).unwrap();
        let mut coll = Collection::new(profile.id, "Watchlist");
        coll.add_item(a.id.clone());
        db.create_collection(&coll, NOW).unwrap();
        // Legacy/corrupt row at the position ceiling: appending
        // must renumber, not overflow in SQL or error raw.
        db.connection()
            .execute(
                "UPDATE collection_items SET position = ?1 WHERE collection_id = ?2",
                params![i64::MAX, coll.id.to_string()],
            )
            .unwrap();
        assert!(db.add_collection_item(coll.id, &b.id, NOW + 1).unwrap());
        let fetched = db.get_collection(coll.id).unwrap().unwrap();
        assert_eq!(fetched.item_ids, [a.id.clone(), b.id.clone()]);
    }

    #[test]
    fn app_settings_round_trip() {
        let (db, _profile) = setup();
        assert!(db.get_app_setting("theme").unwrap().is_none());
        db.set_app_setting("theme", &json!("dark-plum"), NOW)
            .unwrap();
        db.set_app_setting("volume", &json!(0.8), NOW).unwrap();
        assert_eq!(
            db.get_app_setting("theme").unwrap(),
            Some(json!("dark-plum"))
        );
        db.set_app_setting("theme", &json!("graphite-pink"), NOW + 1)
            .unwrap();
        assert_eq!(
            db.get_app_setting("theme").unwrap(),
            Some(json!("graphite-pink"))
        );
        assert!(db.delete_app_setting("theme").unwrap());
        assert!(db.get_app_setting("theme").unwrap().is_none());
    }

    #[test]
    fn extensions_install_enable_disable_uninstall() {
        let (db, _profile) = setup();
        let mut ext = InstalledExtension::new("org.example.meta", "Example Meta", "1.0.0", NOW);
        ext.manifest_url = Some("https://example.com/manifest.json".to_owned());
        db.install_extension(&ext).unwrap();

        let listed = db.list_installed_extensions().unwrap();
        assert_eq!(listed, [ext.clone()]);

        assert!(db.set_extension_enabled(&ext.id, false, NOW + 1).unwrap());
        assert!(!db.list_installed_extensions().unwrap()[0].enabled);
        assert!(!db.set_extension_enabled("missing", true, NOW).unwrap());

        db.set_extension_setting(&ext.id, "api_key_ref", &json!("vault:1"), NOW)
            .unwrap();
        assert_eq!(
            db.get_extension_setting(&ext.id, "api_key_ref").unwrap(),
            Some(json!("vault:1"))
        );

        // Reinstall/upgrade updates in place.
        let mut upgraded = ext.clone();
        upgraded.version = "1.1.0".to_owned();
        upgraded.updated_at = NOW + 2;
        db.install_extension(&upgraded).unwrap();
        let listed = db.list_installed_extensions().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].version, "1.1.0");
        assert_eq!(listed[0].installed_at, NOW);

        assert!(db.uninstall_extension(&ext.id).unwrap());
        assert!(db.list_installed_extensions().unwrap().is_empty());
        // Settings cascade away with the extension.
        assert!(db
            .get_extension_setting(&ext.id, "api_key_ref")
            .unwrap()
            .is_none());
    }

    #[test]
    fn extension_install_record_is_validated_at_db_boundary() {
        let (db, _profile) = setup();
        for bad in [
            InstalledExtension::new("", "Meta", "1.0.0", NOW),
            InstalledExtension::new("   ", "Meta", "1.0.0", NOW),
            InstalledExtension::new("org.example.meta", "", "1.0.0", NOW),
            InstalledExtension::new("org.example.meta", "Meta", "", NOW),
            InstalledExtension::new("x".repeat(257), "Meta", "1.0.0", NOW),
            InstalledExtension::new("org.example.meta", "Bad\u{202e}Name", "1.0.0", NOW),
            InstalledExtension::new("org.example.meta", "Meta", "1.0.0", -1),
        ] {
            assert!(
                matches!(db.install_extension(&bad), Err(DbError::InvalidData(_))),
                "{bad:?}"
            );
        }
        assert!(db.list_installed_extensions().unwrap().is_empty());

        let mut ext = InstalledExtension::new("org.example.meta", "Meta", "1.0.0", NOW);
        ext.transport_url = Some("https://example.com/token".into());
        db.install_extension(&ext).unwrap();
        // Oversized raw manifest / URL are refused, stored record
        // untouched, and errors never echo the values.
        ext.manifest_json = Some("x".repeat(EXTENSION_MANIFEST_JSON_MAX_BYTES + 1));
        assert!(matches!(
            db.install_extension(&ext),
            Err(DbError::InvalidData(_))
        ));
        ext.manifest_json = None;
        ext.transport_url = Some(format!("https://example.com/{}", "t".repeat(8_192)));
        let err = db.install_extension(&ext).unwrap_err();
        assert!(!err.to_string().contains("example.com"), "{err}");
        let stored = db
            .get_installed_extension("org.example.meta")
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.transport_url.as_deref(),
            Some("https://example.com/token")
        );
        assert!(db.get_installed_extension("missing").unwrap().is_none());
    }

    #[test]
    fn extension_health_lifecycle_and_endpoint_reset() {
        let (db, _profile) = setup();
        let mut ext = InstalledExtension::new("org.example.meta", "Meta", "1.0.0", NOW);
        ext.manifest_url = Some("https://example.com/token/manifest.json".into());
        ext.transport_url = Some("https://example.com/token".into());
        db.install_extension(&ext).unwrap();

        assert!(db.get_extension_health(&ext.id).unwrap().is_none());
        assert!(!db.record_extension_success("missing", NOW).unwrap());
        assert!(!db
            .record_extension_failure("missing", ExtensionErrorKind::Timeout, NOW)
            .unwrap());

        assert!(db
            .record_extension_failure(&ext.id, ExtensionErrorKind::Timeout, NOW + 10)
            .unwrap());
        assert!(db
            .record_extension_failure(&ext.id, ExtensionErrorKind::Network, NOW + 20)
            .unwrap());
        let health = db.get_extension_health(&ext.id).unwrap().unwrap();
        assert_eq!(health.consecutive_failures, 2);
        assert_eq!(health.last_error_kind, Some(ExtensionErrorKind::Network));
        assert_eq!(health.last_failure_at, Some(NOW + 20));
        assert!(health.last_success_at.is_none());
        assert!(!health.is_healthy());
        assert!(health.is_degraded(2));
        assert!(!health.is_degraded(3));

        // A skewed earlier clock never moves timestamps backwards.
        assert!(db.record_extension_success(&ext.id, NOW + 5).unwrap());
        let health = db.get_extension_health(&ext.id).unwrap().unwrap();
        assert_eq!(health.consecutive_failures, 0);
        assert_eq!(health.last_error_kind, None);
        assert_eq!(health.last_checked_at, NOW + 20);
        assert_eq!(health.last_success_at, Some(NOW + 5));
        assert!(health.is_healthy());
        assert_eq!(db.list_extension_health().unwrap(), [health]);

        // Same-endpoint refresh preserves health; an endpoint
        // change clears it (new endpoint, unknown reachability).
        let mut refreshed = ext.clone();
        refreshed.version = "1.1.0".into();
        refreshed.updated_at = NOW + 30;
        db.install_extension(&refreshed).unwrap();
        assert!(db.get_extension_health(&ext.id).unwrap().is_some());
        refreshed.transport_url = Some("https://other.example/token".into());
        refreshed.manifest_url = Some("https://other.example/token/manifest.json".into());
        db.install_extension(&refreshed).unwrap();
        assert!(db.get_extension_health(&ext.id).unwrap().is_none());

        assert!(db.record_extension_success(&ext.id, NOW + 40).unwrap());
        assert!(db.clear_extension_health(&ext.id).unwrap());
        assert!(!db.clear_extension_health(&ext.id).unwrap());
        assert!(db.record_extension_success(&ext.id, NOW + 50).unwrap());
        assert!(db.uninstall_extension(&ext.id).unwrap());
        assert!(db.get_extension_health(&ext.id).unwrap().is_none());
        assert!(db.list_extension_health().unwrap().is_empty());
    }

    #[test]
    fn extension_enable_requires_transport_and_settings_are_bounded() {
        let (db, _profile) = setup();
        // Unconfigured record (post-erasure shape): disable is
        // fine, enable is a typed refusal, missing stays false.
        let ext = InstalledExtension::new("org.example.meta", "Meta", "1.0.0", NOW);
        db.install_extension(&ext).unwrap();
        assert!(db.set_extension_enabled(&ext.id, false, NOW + 1).unwrap());
        assert!(matches!(
            db.set_extension_enabled(&ext.id, true, NOW + 2),
            Err(DbError::InvalidData(_))
        ));
        assert!(!db.list_installed_extensions().unwrap()[0].enabled);
        assert!(!db.set_extension_enabled("missing", true, NOW).unwrap());

        let mut configured = ext.clone();
        configured.transport_url = Some("https://example.com/token".into());
        configured.enabled = false;
        configured.updated_at = NOW + 3;
        db.install_extension(&configured).unwrap();
        assert!(db.set_extension_enabled(&ext.id, true, NOW + 4).unwrap());

        assert!(db
            .set_extension_setting(&ext.id, "", &json!(1), NOW)
            .is_err());
        assert!(db
            .set_extension_setting(&ext.id, &"k".repeat(129), &json!(1), NOW)
            .is_err());
        assert!(db
            .set_extension_setting(
                &ext.id,
                "blob",
                &json!("x".repeat(EXTENSION_SETTING_VALUE_MAX_BYTES)),
                NOW
            )
            .is_err());
        db.set_extension_setting(&ext.id, "quality", &json!("1080p"), NOW)
            .unwrap();
        assert!(db.delete_extension_setting(&ext.id, "quality").unwrap());
        assert!(!db.delete_extension_setting(&ext.id, "quality").unwrap());
        assert!(db
            .get_extension_setting(&ext.id, "quality")
            .unwrap()
            .is_none());
    }

    #[test]
    fn uninstall_purges_cache_and_settings() {
        let (db, _profile) = setup();
        let ext = InstalledExtension::new("org.example.meta", "Example Meta", "1.0.0", NOW);
        db.install_extension(&ext).unwrap();
        db.set_extension_setting(&ext.id, "api_key_ref", &json!("vault:1"), NOW)
            .unwrap();
        // Keys in the exact shapes the metadata service writes (v2
        // hashed search, legacy v1 plaintext search, meta), plus a
        // different addon's row that must survive.
        let len = ext.id.len();
        let own_keys = [
            format!("catalog:v2|{len}:{}|movie|top|abc|def|0", ext.id),
            format!("catalog:v1|{len}:{}|movie|search|6:secret|0:|0", ext.id),
            format!("meta:v1|{len}:{}|movie|9:tt0000001", ext.id),
        ];
        for key in &own_keys {
            db.put_cached_metadata(key, &json!({"metas": []}), NOW, NOW + 10_000)
                .unwrap();
        }
        let other = "catalog:v2|4:orgx|movie|top|abc|def|0";
        db.put_cached_metadata(other, &json!({"metas": []}), NOW, NOW + 10_000)
            .unwrap();

        assert!(db.uninstall_extension(&ext.id).unwrap());
        for key in &own_keys {
            assert!(
                db.get_cached_metadata(key, NOW).unwrap().is_none(),
                "cache row {key} must be purged on uninstall"
            );
        }
        assert!(db.get_cached_metadata(other, NOW).unwrap().is_some());
        assert!(db
            .get_extension_setting(&ext.id, "api_key_ref")
            .unwrap()
            .is_none());
        // Second uninstall: not installed, but orphan purge is a no-op.
        assert!(!db.uninstall_extension(&ext.id).unwrap());
    }

    #[test]
    fn cached_metadata_expiry() {
        let (db, _profile) = setup();
        db.put_cached_metadata(
            "meta:imdb:tt0133093",
            &json!({"title": "The Matrix"}),
            NOW,
            NOW + 3600,
        )
        .unwrap();
        assert_eq!(
            db.get_cached_metadata("meta:imdb:tt0133093", NOW + 10)
                .unwrap(),
            Some(json!({"title": "The Matrix"}))
        );
        // At/after expiry: missing, and the row is gone.
        assert!(db
            .get_cached_metadata("meta:imdb:tt0133093", NOW + 3600)
            .unwrap()
            .is_none());
        assert!(db
            .get_cached_metadata("meta:imdb:tt0133093", NOW)
            .unwrap()
            .is_none());

        db.put_cached_metadata("a", &json!(1), NOW, NOW + 10)
            .unwrap();
        db.put_cached_metadata("b", &json!(2), NOW, NOW + 10_000)
            .unwrap();
        assert_eq!(db.purge_expired_cache(NOW + 100).unwrap(), 1);
        assert_eq!(
            db.get_cached_metadata("b", NOW + 100).unwrap(),
            Some(json!(2))
        );
    }

    #[test]
    fn downloads_round_trip() {
        let (db, profile) = setup();
        let item = movie("tt0133093", "The Matrix");
        db.upsert_media_item(&item, NOW).unwrap();
        let download = Download {
            id: Uuid::new_v4(),
            profile_id: Some(profile.id),
            media_id: item.id.clone(),
            source_url: "https://example.com/matrix.mp4".to_owned(),
            local_path: Some("/tmp/matrix.mp4".to_owned()),
            status: DownloadStatus::Queued,
            bytes_total: None,
            bytes_downloaded: 0,
            created_at: NOW,
            updated_at: NOW,
        };
        db.insert_download(&download).unwrap();
        assert_eq!(
            db.list_downloads().unwrap().as_slice(),
            std::slice::from_ref(&download)
        );

        assert!(db
            .update_download_progress(
                download.id,
                DownloadStatus::Downloading,
                1024,
                Some(4096),
                NOW + 1
            )
            .unwrap());
        let listed = db.list_downloads().unwrap();
        assert_eq!(listed[0].status, DownloadStatus::Downloading);
        assert_eq!(listed[0].bytes_downloaded, 1024);
        assert_eq!(listed[0].bytes_total, Some(4096));

        assert!(db.delete_download(download.id).unwrap());
        assert!(db.list_downloads().unwrap().is_empty());
    }

    #[test]
    fn deleting_profile_cascades() {
        let (db, profile) = setup();
        let item = movie("tt0133093", "The Matrix");
        db.upsert_media_item(&item, NOW).unwrap();
        db.add_favorite(profile.id, &item.id, NOW).unwrap();
        db.save_playback_progress(
            profile.id,
            &item.id,
            None,
            WatchProgress::new(10.0, 100.0).unwrap(),
            NOW,
        )
        .unwrap();
        let collection = Collection::new(profile.id, "Watchlist");
        db.create_collection(&collection, NOW).unwrap();

        assert!(db.delete_profile(profile.id).unwrap());
        assert!(db.list_favorites(profile.id).unwrap().is_empty());
        assert!(db.continue_watching(profile.id, 10).unwrap().is_empty());
        assert!(db.list_collections(profile.id).unwrap().is_empty());
        // The media item itself is not owned by the profile.
        assert!(db.get_media_item(&item.id).unwrap().is_some());
    }

    #[test]
    fn watch_history_records() {
        let (db, profile) = setup();
        let item = movie("tt0133093", "The Matrix");
        db.upsert_media_item(&item, NOW).unwrap();
        let id = db
            .record_watch_history(
                profile.id,
                &item.id,
                None,
                WatchProgress::new(8160.0, 8160.0).unwrap(),
                NOW,
            )
            .unwrap();
        assert!(id > 0);
        // History for missing media violates FK.
        assert!(db
            .record_watch_history(
                profile.id,
                &MediaId::imdb("tt9999999").unwrap(),
                None,
                WatchProgress::new(1.0, 2.0).unwrap(),
                NOW,
            )
            .is_err());
    }

    fn history_count(db: &Database, profile_id: Uuid) -> i64 {
        db.conn
            .query_row(
                "SELECT COUNT(*) FROM watch_history WHERE profile_id = ?1",
                params![profile_id.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// STAT-1: real playback writes only progress, so the finish
    /// transition itself must land in history — otherwise DB
    /// statistics (history semantics) re-date the finish to the
    /// latest progress save and lose it entirely on rewatch.
    #[test]
    fn finished_progress_transition_records_history_once() {
        let (db, profile) = setup();
        let film = movie("tt0000001", "Film");
        db.upsert_media_item(&film, NOW).unwrap();
        let day = 86_400;
        let finished_at = NOW - 40 * day;
        let save = |position: f64, at: i64| {
            db.save_playback_progress(
                profile.id,
                &film.id,
                None,
                WatchProgress::new(position, 3600.0).unwrap(),
                at,
            )
            .unwrap()
        };

        // Unfinished saves never fabricate history.
        save(600.0, finished_at - 3600);
        assert_eq!(history_count(&db, profile.id), 0);
        // The finish transition records exactly one history entry…
        save(3600.0, finished_at);
        assert_eq!(history_count(&db, profile.id), 1);
        // …and repeated finished saves (periodic sink, pause, stop)
        // neither duplicate it nor re-date the first finish.
        save(3600.0, NOW);
        assert_eq!(history_count(&db, profile.id), 1);

        // Rewatch overwrites progress to unfinished: the finish,
        // its estimate, and its weekly bucket survive via history.
        save(600.0, NOW + 60);
        let stats = db.statistics(profile.id, NOW + 120).unwrap();
        assert!(stats.has_history);
        assert_eq!(stats.movies_finished, 1);
        assert_eq!(stats.estimated_watched_secs, 3600.0);
        assert_eq!(stats.finishes_last_12_weeks[6], 1);
        assert_eq!(stats.finishes_last_12_weeks[11], 0);

        // Clearing progress leaves a history-only title: statistics
        // still count it and the saved-smart-collection universe
        // (STAT-2) still contains it as Finished.
        assert!(db
            .clear_playback_progress(profile.id, &film.id, None)
            .unwrap());
        let stats = db.statistics(profile.id, NOW + 120).unwrap();
        assert_eq!(stats.movies_finished, 1);
        let finished_rules = lighthouse_core::SmartCollectionRules::new(
            lighthouse_core::MatchMode::All,
            vec![lighthouse_core::SmartRule::Finished { value: true }],
        );
        let members = db
            .evaluate_smart_collection_rules(profile.id, &finished_rules)
            .unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].id, film.id);

        // Finishing a genuine rewatch is a new history event, but
        // the first finish keeps its weekly bucket.
        save(600.0, NOW + day);
        save(3600.0, NOW + day + 3600);
        assert_eq!(history_count(&db, profile.id), 2);
        let stats = db.statistics(profile.id, NOW + day + 7200).unwrap();
        assert_eq!(stats.movies_finished, 1);
        assert_eq!(stats.finishes_last_12_weeks[6], 1);
    }

    /// The explicit history writers must not double-record when
    /// they pair a history append with a finished progress save
    /// (`record_watch_at` order, `mark_watched`).
    #[test]
    fn explicit_history_writers_do_not_double_record_finish() {
        let (db, profile) = setup();
        let film = movie("tt0000001", "Film");
        let other = movie("tt0000002", "Other");
        db.upsert_media_item(&film, NOW).unwrap();
        db.upsert_media_item(&other, NOW).unwrap();
        let finished = WatchProgress::new(3600.0, 3600.0).unwrap();

        // record_watch_history first, then the same finished save.
        db.record_watch_history(profile.id, &film.id, None, finished, NOW)
            .unwrap();
        db.save_playback_progress(profile.id, &film.id, None, finished, NOW)
            .unwrap();
        assert_eq!(history_count(&db, profile.id), 1);

        // mark_watched: one transition, one history row; idempotent.
        assert!(db
            .mark_watched(profile.id, &other.id, None, Some(3600.0), NOW)
            .unwrap());
        assert!(!db
            .mark_watched(profile.id, &other.id, None, Some(3600.0), NOW + 1)
            .unwrap());
        assert_eq!(history_count(&db, profile.id), 2);
    }

    #[test]
    fn dismissal_undo_round_trip() {
        let (db, profile) = setup();
        let item = movie("tt0133093", "The Matrix");
        let other = movie("tt0068646", "The Godfather");
        db.upsert_media_item(&item, NOW).unwrap();
        db.upsert_media_item(&other, NOW).unwrap();
        let half = WatchProgress::new(1800.0, 3600.0).unwrap();
        db.save_playback_progress(profile.id, &item.id, None, half, NOW)
            .unwrap();
        db.save_playback_progress(profile.id, &other.id, None, half, NOW + 10)
            .unwrap();
        assert_eq!(db.continue_watching(profile.id, 10).unwrap().len(), 2);

        // Dismiss: tombstone written, card hidden, progress untouched.
        assert!(db
            .dismiss_continue_watching(profile.id, &item.id, None, 1800.0, NOW + 20)
            .unwrap());
        assert!(db
            .is_continue_watching_dismissed(profile.id, &item.id, None)
            .unwrap());
        assert!(!db
            .is_continue_watching_dismissed(profile.id, &other.id, None)
            .unwrap());
        let titles: Vec<String> = db
            .continue_watching(profile.id, 10)
            .unwrap()
            .into_iter()
            .map(|entry| entry.media.title)
            .collect();
        assert_eq!(titles, ["The Godfather"]);
        assert_eq!(
            db.get_playback_progress(profile.id, &item.id, None)
                .unwrap()
                .unwrap()
                .progress,
            half
        );
        let dismissals = db.list_continue_watching_dismissals(profile.id).unwrap();
        assert_eq!(dismissals.len(), 1);
        assert_eq!(dismissals[0].media_id, item.id);
        assert_eq!(dismissals[0].episode, None);
        assert_eq!(dismissals[0].position_secs, 1800.0);
        assert_eq!(dismissals[0].dismissed_at, NOW + 20);

        // Undo: tombstone deleted, card restored; second undo is a no-op.
        assert!(db
            .undismiss_continue_watching(profile.id, &item.id, None)
            .unwrap());
        assert!(!db
            .is_continue_watching_dismissed(profile.id, &item.id, None)
            .unwrap());
        assert_eq!(db.continue_watching(profile.id, 10).unwrap().len(), 2);
        assert!(!db
            .undismiss_continue_watching(profile.id, &item.id, None)
            .unwrap());
        assert!(db
            .list_continue_watching_dismissals(profile.id)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn dismissal_resurfaces_after_advancing_and_on_restart() {
        let (db, profile) = setup();
        let item = movie("tt0133093", "The Matrix");
        db.upsert_media_item(&item, NOW).unwrap();
        db.save_playback_progress(
            profile.id,
            &item.id,
            None,
            WatchProgress::new(1800.0, 3600.0).unwrap(),
            NOW,
        )
        .unwrap();
        assert!(db
            .dismiss_continue_watching(profile.id, &item.id, None, 1800.0, NOW)
            .unwrap());

        // Advancing 30 s (< 60 s resurface advance): still hidden.
        db.save_playback_progress(
            profile.id,
            &item.id,
            None,
            WatchProgress::new(1830.0, 3600.0).unwrap(),
            NOW + 30,
        )
        .unwrap();
        assert!(db.continue_watching(profile.id, 10).unwrap().is_empty());

        // Advancing past snapshot + 60 s: card returns, tombstone kept.
        db.save_playback_progress(
            profile.id,
            &item.id,
            None,
            WatchProgress::new(1861.0, 3600.0).unwrap(),
            NOW + 61,
        )
        .unwrap();
        assert_eq!(db.continue_watching(profile.id, 10).unwrap().len(), 1);
        assert!(db
            .is_continue_watching_dismissed(profile.id, &item.id, None)
            .unwrap());

        // Re-dismiss at the new position, then restart from the
        // beginning: below the snapshot, so the card shows again.
        assert!(!db
            .dismiss_continue_watching(profile.id, &item.id, None, 1861.0, NOW + 70)
            .unwrap());
        assert!(db.continue_watching(profile.id, 10).unwrap().is_empty());
        db.save_playback_progress(
            profile.id,
            &item.id,
            None,
            WatchProgress::new(120.0, 3600.0).unwrap(),
            NOW + 100,
        )
        .unwrap();
        assert_eq!(db.continue_watching(profile.id, 10).unwrap().len(), 1);
    }

    #[test]
    fn dismissal_is_episode_scoped_and_cascades() {
        let (db, profile) = setup();
        let series = movie("tt0903747", "Breaking Bad");
        db.upsert_media_item(&series, NOW).unwrap();
        let progress = WatchProgress::new(600.0, 3000.0).unwrap();
        db.save_playback_progress(profile.id, &series.id, Some((1, 1)), progress, NOW)
            .unwrap();
        db.save_playback_progress(profile.id, &series.id, Some((1, 2)), progress, NOW + 10)
            .unwrap();

        // Dismissing S1E2 hides only that episode's row.
        assert!(db
            .dismiss_continue_watching(profile.id, &series.id, Some((1, 2)), 600.0, NOW + 20)
            .unwrap());
        let items = db.continue_watching(profile.id, 10).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].episode, Some((1, 1)));
        let dismissals = db.list_continue_watching_dismissals(profile.id).unwrap();
        assert_eq!(dismissals[0].episode, Some((1, 2)));

        // Dismissal for missing media violates FK; bad positions are
        // rejected before reaching the database.
        assert!(db
            .dismiss_continue_watching(
                profile.id,
                &MediaId::imdb("tt9999999").unwrap(),
                None,
                0.0,
                NOW,
            )
            .is_err());
        assert!(db
            .dismiss_continue_watching(profile.id, &series.id, None, f64::NAN, NOW)
            .is_err());
        assert!(db
            .dismiss_continue_watching(profile.id, &series.id, None, -1.0, NOW)
            .is_err());

        // Deleting the media item cascades the tombstone away.
        assert!(db.delete_media_item(&series.id).unwrap());
        assert!(db
            .list_continue_watching_dismissals(profile.id)
            .unwrap()
            .is_empty());
    }

    /// Seeds `rows` media items with progress for one profile: even
    /// rows finished, odd rows half-watched, `updated_at` increasing
    /// with the row number. Raw SQL in one transaction — seeding via
    /// repository calls would dominate the timing test.
    fn seed_progress_rows(db: &Database, profile_id: Uuid, rows: i64) {
        let tx = db.conn.unchecked_transaction().unwrap();
        {
            let mut media = tx
                .prepare_cached(
                    "INSERT INTO media_items (provider, external_id, kind, title, \
                         genres_json, created_at, updated_at) \
                     VALUES ('imdb', ?1, 'movie', ?2, '[]', ?3, ?3)",
                )
                .unwrap();
            let mut progress = tx
                .prepare_cached(
                    "INSERT INTO playback_progress (profile_id, provider, \
                         external_id, episode_key, position_secs, duration_secs, \
                         updated_at) \
                     VALUES (?1, 'imdb', ?2, '', ?3, 3600, ?4)",
                )
                .unwrap();
            for i in 0..rows {
                let external_id = format!("tt{i:07}");
                media
                    .execute(params![external_id, format!("Movie {i}"), NOW])
                    .unwrap();
                // Even rows finished (97%), odd rows half-watched.
                let position = if i % 2 == 0 { 3500.0 } else { 1800.0 };
                progress
                    .execute(params![
                        profile_id.to_string(),
                        external_id,
                        position,
                        NOW + i
                    ])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }

    #[test]
    fn continue_watching_plan_uses_covering_index() {
        let (db, profile) = setup();
        seed_progress_rows(&db, profile.id, 10_000);

        let mut stmt = db
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {CONTINUE_WATCHING_SQL}"))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(
                params![
                    profile.id.to_string(),
                    FINISHED_REMAINING_FRACTION,
                    FINISHED_THRESHOLD_MIN_SECS,
                    FINISHED_THRESHOLD_MIN_FRACTION,
                    FINISHED_THRESHOLD_MAX_SECS,
                    24,
                    DISMISSAL_RESURFACE_ADVANCE_SECS,
                    0
                ],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .map(|line| line.unwrap())
            .collect();
        let plan = plan.join("\n");
        assert!(
            plan.contains("USING COVERING INDEX idx_playback_progress_cw"),
            "continue-watching plan must use the covering index:\n{plan}"
        );
        assert!(
            !plan.contains("SCAN p") && !plan.contains("USE TEMP B-TREE"),
            "continue-watching plan must not scan/sort progress rows:\n{plan}"
        );
    }

    #[test]
    fn list_all_playback_progress_plan_uses_covering_index() {
        let (db, profile) = setup();
        seed_progress_rows(&db, profile.id, 10_000);

        let mut stmt = db
            .conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {LIST_ALL_PLAYBACK_PROGRESS_SQL}"
            ))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(params![profile.id.to_string()], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .map(|line| line.unwrap())
            .collect();
        let plan = plan.join("\n");
        assert!(
            plan.contains("USING COVERING INDEX idx_playback_progress_cw"),
            "list-all-progress plan must use the covering index:\n{plan}"
        );
        assert!(
            !plan.contains("SCAN p") && !plan.contains("USE TEMP B-TREE"),
            "list-all-progress plan must not scan/sort progress rows:\n{plan}"
        );
        // And it really returns the whole raw set, half of it finished.
        let entries = db.list_all_playback_progress(profile.id).unwrap();
        assert_eq!(entries.len(), 10_000);
        assert_eq!(
            entries.iter().filter(|e| e.progress.is_finished()).count(),
            5_000
        );
    }

    #[test]
    fn continue_watching_10k_rows_within_frame_budget() {
        let (db, profile) = setup();
        seed_progress_rows(&db, profile.id, 10_000);

        // Warm up (statement cache, page cache), then measure.
        for _ in 0..3 {
            assert_eq!(db.continue_watching(profile.id, 24).unwrap().len(), 24);
        }
        let mut samples_ms: Vec<f64> = (0..20)
            .map(|_| {
                let started = std::time::Instant::now();
                let items = db.continue_watching(profile.id, 24).unwrap();
                let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(items.len(), 24);
                // Newest unfinished row is i = 9999 (odd = half-watched).
                assert_eq!(items[0].media.title, "Movie 9999");
                elapsed
            })
            .collect();
        samples_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let min_ms = samples_ms[0];
        let median_ms = samples_ms[samples_ms.len() / 2];
        eprintln!(
            "continue_watching(24) @10k progress rows: min {min_ms:.3} ms, \
             median {median_ms:.3} ms (budget 16 ms)"
        );
        // Acceptance is <= 16 ms; the covering index makes this
        // sub-millisecond, so assert the real budget on the best
        // sample (robust to scheduler noise on a shared VM).
        assert!(
            min_ms <= 16.0,
            "continue_watching min {min_ms:.3} ms exceeds 16 ms budget \
             (median {median_ms:.3} ms)"
        );
    }

    #[test]
    fn playback_progress_pagination_walks_whole_set_without_dupes() {
        let (db, profile) = setup();
        // 25 rows, deliberate updated_at ties (groups of 5) so the
        // tie-break columns are exercised by the keyset cursor.
        for i in 0..25 {
            let item = movie(&format!("tt{i:07}"), &format!("Movie {i}"));
            db.upsert_media_item(&item, NOW).unwrap();
            db.save_playback_progress(
                profile.id,
                &item.id,
                None,
                WatchProgress::new(10.0, 100.0).unwrap(),
                NOW + (i / 5),
            )
            .unwrap();
        }
        assert_eq!(db.count_playback_progress(profile.id).unwrap(), 25);
        let all = db.list_all_playback_progress(profile.id).unwrap();

        let mut paged = Vec::new();
        let mut cursor = None;
        let mut pages = 0;
        loop {
            let page = db
                .list_playback_progress_page(profile.id, 10, cursor.as_ref())
                .unwrap();
            pages += 1;
            assert_eq!(page.skipped_corrupt, 0);
            paged.extend(page.entries);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
            assert!(pages < 10, "pagination did not terminate");
        }
        assert_eq!(pages, 3);
        assert_eq!(paged, all, "pages must reproduce list_all exactly");

        // limit 0, oversized limit clamp, unknown profile.
        let empty = db.list_playback_progress_page(profile.id, 0, None).unwrap();
        assert!(empty.entries.is_empty() && empty.next_cursor.is_none());
        let clamped = db
            .list_playback_progress_page(profile.id, usize::MAX, None)
            .unwrap();
        assert_eq!(clamped.entries.len(), 25);
        assert!(clamped.next_cursor.is_none());
        let ghost = db
            .list_playback_progress_page(Uuid::new_v4(), 10, None)
            .unwrap();
        assert!(ghost.entries.is_empty() && ghost.next_cursor.is_none());
    }

    #[test]
    fn playback_progress_page_plan_uses_covering_index() {
        let (db, profile) = setup();
        seed_progress_rows(&db, profile.id, 10_000);
        let plan_of = |sql: &str, after: bool| -> String {
            let mut stmt = db
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let rows: Vec<String> = if after {
                stmt.query_map(
                    params![profile.id.to_string(), NOW, "imdb", "tt0005000", "", 51_i64],
                    |row| row.get::<_, String>(3),
                )
                .unwrap()
                .map(|line| line.unwrap())
                .collect()
            } else {
                stmt.query_map(params![profile.id.to_string(), 51_i64], |row| {
                    row.get::<_, String>(3)
                })
                .unwrap()
                .map(|line| line.unwrap())
                .collect()
            };
            rows.join("\n")
        };
        for (sql, after) in [
            (PLAYBACK_PROGRESS_PAGE_SQL, false),
            (PLAYBACK_PROGRESS_PAGE_AFTER_SQL, true),
        ] {
            let plan = plan_of(sql, after);
            assert!(
                plan.contains("USING COVERING INDEX idx_playback_progress_cw"),
                "page plan must use covering index:\n{plan}"
            );
            assert!(
                !plan.contains("USE TEMP B-TREE"),
                "page plan must not sort:\n{plan}"
            );
        }
        // Deep page via cursor stays bounded and correct.
        let first = db
            .list_playback_progress_page(profile.id, 50, None)
            .unwrap();
        assert_eq!(first.entries.len(), 50);
        let second = db
            .list_playback_progress_page(profile.id, 50, first.next_cursor.as_ref())
            .unwrap();
        assert_eq!(second.entries.len(), 50);
        assert_ne!(
            first.entries[0].media.id, second.entries[0].media.id,
            "cursor must advance"
        );
    }

    #[test]
    fn mark_watched_unwatched_and_clear_history() {
        let (db, profile) = setup();
        let other = Profile::new("Other");
        db.create_profile(&other, NOW).unwrap();
        let film = movie("tt0000001", "Film");
        db.upsert_media_item(&film, NOW).unwrap();
        db.add_favorite(profile.id, &film.id, NOW).unwrap();

        // Unknown duration: sentinel finished, history recorded.
        assert!(db
            .mark_watched(profile.id, &film.id, None, None, NOW)
            .unwrap());
        let record = db
            .get_playback_progress(profile.id, &film.id, None)
            .unwrap()
            .unwrap();
        assert!(record.progress.is_finished());
        // Idempotent: no second transition / history row.
        assert!(!db
            .mark_watched(profile.id, &film.id, None, Some(5400.0), NOW + 1)
            .unwrap());
        assert_eq!(db.clear_watch_history(profile.id).unwrap(), 1);
        // History cleared but progress (watched) kept.
        assert!(db
            .get_playback_progress(profile.id, &film.id, None)
            .unwrap()
            .is_some());

        // Unwatched removes progress; second call is a no-op.
        assert!(db.mark_unwatched(profile.id, &film.id, None).unwrap());
        assert!(db
            .get_playback_progress(profile.id, &film.id, None)
            .unwrap()
            .is_none());
        assert!(!db.mark_unwatched(profile.id, &film.id, None).unwrap());

        // Explicit duration + in-progress position: finished at
        // the real duration; invalid durations rejected.
        db.save_playback_progress(
            profile.id,
            &film.id,
            None,
            WatchProgress::new(100.0, 5400.0).unwrap(),
            NOW,
        )
        .unwrap();
        assert!(db
            .mark_watched(profile.id, &film.id, None, None, NOW + 2)
            .unwrap());
        let record = db
            .get_playback_progress(profile.id, &film.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(record.progress.duration_secs, 5400.0);
        assert!(db
            .mark_watched(profile.id, &film.id, None, Some(0.0), NOW)
            .is_err());
        assert!(db
            .mark_watched(profile.id, &film.id, None, Some(f64::NAN), NOW)
            .is_err());
        // Missing media/profile: FK error, nothing written.
        assert!(db
            .mark_watched(
                profile.id,
                &MediaId::imdb("tt9999999").unwrap(),
                None,
                None,
                NOW
            )
            .is_err());

        // clear_history: everything watch-related for this
        // profile only; favorites/library/other profile kept.
        db.save_playback_progress(
            other.id,
            &film.id,
            None,
            WatchProgress::new(5.0, 100.0).unwrap(),
            NOW,
        )
        .unwrap();
        db.dismiss_continue_watching(profile.id, &film.id, None, 0.0, NOW)
            .unwrap();
        let report = db.clear_history(profile.id).unwrap();
        assert_eq!(report.watch_history, 1);
        assert_eq!(report.playback_progress, 1);
        assert_eq!(report.dismissals, 1);
        assert_eq!(db.count_playback_progress(profile.id).unwrap(), 0);
        assert_eq!(db.count_playback_progress(other.id).unwrap(), 1);
        assert!(db.is_favorite(profile.id, &film.id).unwrap());
        assert!(db.continue_watching(profile.id, 10).unwrap().is_empty());
        // Clearing again is a clean no-op.
        assert_eq!(
            db.clear_history(profile.id).unwrap(),
            ClearHistoryReport::default()
        );
    }

    #[test]
    fn corrupt_rows_are_isolated_not_fatal() {
        let (db, profile) = setup();
        for i in 1..=3 {
            let item = movie(&format!("tt{i:07}"), &format!("Movie {i}"));
            db.upsert_media_item(&item, NOW).unwrap();
            db.add_favorite(profile.id, &item.id, NOW + i).unwrap();
            db.save_playback_progress(
                profile.id,
                &item.id,
                None,
                WatchProgress::new(10.0, 100.0).unwrap(),
                NOW + i,
            )
            .unwrap();
        }
        db.conn
            .execute_batch(
                "UPDATE media_items SET genres_json='not json' \
                 WHERE external_id='tt0000001'; \
                 UPDATE playback_progress SET position_secs=-50 \
                 WHERE external_id='tt0000002'; \
                 INSERT INTO profiles VALUES ('not-a-uuid','Ghost',NULL,1,1)",
            )
            .unwrap();

        // Favorites: corrupt genres degrade to none, item kept.
        let favorites = db.list_favorites(profile.id).unwrap();
        assert_eq!(favorites.len(), 3);
        assert!(favorites
            .iter()
            .find(|item| item.id.external_id == "tt0000001")
            .unwrap()
            .genres
            .is_empty());
        // Profiles: bad uuid skipped, real profile kept.
        assert_eq!(db.list_profiles().unwrap().len(), 1);
        // Progress lists: negative-position row skipped.
        assert_eq!(db.list_all_playback_progress(profile.id).unwrap().len(), 2);
        assert_eq!(db.continue_watching(profile.id, 10).unwrap().len(), 2);
        // Pagination: skipped counted, cursor still advances past it.
        let page = db.list_playback_progress_page(profile.id, 2, None).unwrap();
        assert_eq!(page.skipped_corrupt, 1);
        assert_eq!(page.entries.len(), 1);
        let next = db
            .list_playback_progress_page(profile.id, 2, page.next_cursor.as_ref())
            .unwrap();
        assert_eq!(next.entries.len(), 1);
        assert!(next.next_cursor.is_none());
        // Single-row read of the corrupt row fails typed.
        assert!(matches!(
            db.get_playback_progress(profile.id, &MediaId::imdb("tt0000002").unwrap(), None),
            Err(DbError::InvalidData(_))
        ));
    }

    #[test]
    fn continue_watching_corrupt_newest_row_does_not_consume_limit() {
        // A type-corrupt row sorts first (text updated_at above
        // every integer) and is skipped in Rust; it must not eat
        // the single LIMIT slot and hide the valid card behind it.
        let (mut db, profile) = setup();
        let good = movie("tt0000001", "Good");
        let bad = movie("tt0000002", "Bad");
        db.upsert_media_item(&good, NOW).unwrap();
        db.upsert_media_item(&bad, NOW).unwrap();
        db.save_playback_progress(
            profile.id,
            &good.id,
            None,
            WatchProgress::new(900.0, 3600.0).unwrap(),
            NOW,
        )
        .unwrap();
        db.connection_mut()
            .execute(
                "INSERT INTO playback_progress VALUES \
                 (?1,'imdb','tt0000002','',NULL,NULL,900,3600,'soon')",
                params![profile.id.to_string()],
            )
            .unwrap();
        let items = db.continue_watching(profile.id, 1).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].media.title, "Good");
        assert_eq!(items[0].progress.position_secs, 900.0);
        // Finished-clamp removal at the same limit: finishing the
        // good title removes it from CW (no corrupt-row refill).
        db.save_playback_progress(
            profile.id,
            &good.id,
            None,
            WatchProgress::new(3550.0, 3600.0).unwrap(),
            NOW + 10,
        )
        .unwrap();
        assert!(db.continue_watching(profile.id, 1).unwrap().is_empty());
    }

    #[test]
    fn purge_cache_to_byte_limit_evicts_expired_then_oldest() {
        let (db, _profile) = setup();
        // Payloads are JSON strings; stored size = key bytes + payload
        // bytes (quotes included). Each entry below: 1-byte key +
        // 102-byte payload = 103 bytes.
        let payload = json!("x".repeat(100));
        for (key, fetched_at, expires_at) in [
            ("a", NOW, NOW + 10), // expired at purge time
            ("b", NOW + 1, NOW + 10_000),
            ("c", NOW + 2, NOW + 10_000),
            ("d", NOW + 3, NOW + 10_000),
        ] {
            db.put_cached_metadata(key, &payload, fetched_at, expires_at)
                .unwrap();
        }

        // Limit fits exactly the two newest (206 bytes): the expired
        // entry goes first, then the oldest survivor.
        assert_eq!(
            db.purge_cache_to_byte_limit(NOW + 100, 206).unwrap(),
            2,
            "expired a + oldest b evicted"
        );
        assert!(db.get_cached_metadata("b", NOW + 100).unwrap().is_none());
        assert!(db.get_cached_metadata("c", NOW + 100).unwrap().is_some());
        assert!(db.get_cached_metadata("d", NOW + 100).unwrap().is_some());

        // Already under the limit: nothing more is evicted.
        assert_eq!(db.purge_cache_to_byte_limit(NOW + 100, 206).unwrap(), 0);
        assert_eq!(
            db.purge_cache_to_byte_limit(NOW + 100, CACHED_METADATA_MAX_BYTES)
                .unwrap(),
            0
        );

        // A zero (or negative) limit empties the cache.
        assert_eq!(db.purge_cache_to_byte_limit(NOW + 100, 0).unwrap(), 2);
        assert!(db.get_cached_metadata("c", NOW + 100).unwrap().is_none());
        db.put_cached_metadata("e", &payload, NOW, NOW + 10_000)
            .unwrap();
        assert_eq!(db.purge_cache_to_byte_limit(NOW + 100, -1).unwrap(), 1);
    }

    #[test]
    fn purge_cache_to_byte_limit_counts_utf8_bytes() {
        let (db, _profile) = setup();
        // 'é' is 2 bytes in UTF-8: payload = 2 quotes + 50*2 = 102
        // bytes, + 1-byte key = 103. A character-count estimate (53)
        // would wrongly keep it under a 60-byte limit.
        db.put_cached_metadata("k", &json!("é".repeat(50)), NOW, NOW + 10_000)
            .unwrap();
        assert_eq!(db.purge_cache_to_byte_limit(NOW, 60).unwrap(), 1);
        assert!(db.get_cached_metadata("k", NOW).unwrap().is_none());
    }

    /// T15-2: the 64 MiB bound is enforced during the session, not
    /// only by an explicit/startup purge. Writing 80 MiB through
    /// puts alone (no purge call) must leave the cache within
    /// bounds, oldest entries evicted, newest kept.
    #[test]
    fn put_cached_metadata_enforces_bound_amortized() {
        let (db, _profile) = setup();
        // 4 MiB payloads: every second put crosses the 8 MiB purge
        // interval, so the final (20th) put ends with a purge.
        let payload = json!("x".repeat(4 * 1024 * 1024));
        for i in 0..20 {
            db.put_cached_metadata(&format!("k{i:02}"), &payload, NOW + i, NOW + 10_000)
                .unwrap();
        }
        // Already within bounds: an explicit purge deletes nothing.
        assert_eq!(
            db.purge_cache_to_byte_limit(NOW + 100, CACHED_METADATA_MAX_BYTES)
                .unwrap(),
            0,
            "amortized purges during puts already enforced the bound"
        );
        // 80 MiB written, 64 MiB bound: oldest evicted, newest kept.
        assert!(db.get_cached_metadata("k00", NOW + 100).unwrap().is_none());
        assert!(db.get_cached_metadata("k19", NOW + 100).unwrap().is_some());
    }

    #[test]
    fn type_corrupt_rows_do_not_poison_lists_and_fail_verify() {
        // DB-8: non-STRICT tables store wrong-typed values; one
        // such row must be skipped (logged) by list mappers, not
        // hide every good row, and verify() must see the type
        // corruption.
        let (mut db, profile) = setup();
        let good = movie("tt0000001", "Good");
        db.upsert_media_item(&good, NOW).unwrap();
        db.add_favorite(profile.id, &good.id, NOW).unwrap();
        db.connection_mut()
            .execute_batch(&format!(
                "INSERT INTO media_items VALUES \
                 ('imdb','tt0000002','movie','Bad','abc','[]',NULL,NULL,NULL,'xyz',{NOW},{NOW}); \
                 INSERT INTO favorites VALUES ('{}','imdb','tt0000002',{NOW}); \
                 INSERT INTO profiles VALUES (x'00ff','Bad',NULL,'soon','soon'); \
                 INSERT INTO seasons VALUES ('imdb','tt0000001',1,'S1',NULL); \
                 INSERT INTO episodes VALUES \
                   ('imdb','tt0000001',1,1,'Pilot',NULL,60,NULL,NULL); \
                 PRAGMA foreign_keys = OFF; \
                 INSERT INTO seasons VALUES ('imdb','tt0000001','x','Bad',NULL); \
                 INSERT INTO episodes VALUES \
                   ('imdb','tt0000001','x','y','Bad',NULL,'long',NULL,NULL); \
                 INSERT INTO collections VALUES \
                   (x'01','{}','Bad',NULL,{NOW},{NOW}); \
                 INSERT INTO installed_extensions VALUES \
                   ('org.bad','Bad','1',NULL,NULL,1,'soon','soon',NULL); \
                 INSERT INTO continue_watching_dismissals VALUES \
                   ('{}','imdb','tt0000002','', 'soon', {NOW})",
                profile.id, profile.id, profile.id
            ))
            .unwrap();
        let ext = InstalledExtension::new("org.good", "Good", "1.0.0", NOW);
        db.install_extension(&ext).unwrap();
        assert!(db
            .dismiss_continue_watching(profile.id, &good.id, None, 10.0, NOW)
            .unwrap());

        assert_eq!(
            db.list_profiles().unwrap().len(),
            1,
            "blob-id profile skipped"
        );
        let favorites = db.list_favorites(profile.id).unwrap();
        assert_eq!(favorites.len(), 1);
        assert_eq!(favorites[0].title, "Good");
        assert_eq!(db.list_seasons(&good.id).unwrap().len(), 1);
        assert_eq!(db.list_episodes(&good.id).unwrap().len(), 1);
        assert!(db.list_collections(profile.id).unwrap().is_empty());
        let extensions = db.list_installed_extensions().unwrap();
        assert_eq!(extensions.len(), 1);
        assert_eq!(extensions[0].id, "org.good");
        assert_eq!(
            db.list_continue_watching_dismissals(profile.id)
                .unwrap()
                .len(),
            1,
            "text position_secs dismissal skipped"
        );

        let err = db.verify().unwrap_err();
        assert!(
            err.to_string().contains("type"),
            "verify must report type corruption: {err}"
        );
    }

    #[test]
    fn progress_page_skips_type_corrupt_cursor_row() {
        // DB-8: a progress row whose cursor columns are
        // wrong-typed must be counted skipped and pagination must
        // still reach the good rows behind it.
        let (mut db, profile) = setup();
        let good = movie("tt0000001", "Good");
        let bad = movie("tt0000002", "Bad");
        db.upsert_media_item(&good, NOW).unwrap();
        db.upsert_media_item(&bad, NOW).unwrap();
        db.save_playback_progress(
            profile.id,
            &good.id,
            None,
            WatchProgress::new(10.0, 100.0).unwrap(),
            NOW,
        )
        .unwrap();
        db.connection_mut()
            .execute(
                "INSERT INTO playback_progress VALUES \
                 (?1,'imdb','tt0000002','',NULL,NULL,10,100,'soon')",
                params![profile.id.to_string()],
            )
            .unwrap();
        let page = db.list_playback_progress_page(profile.id, 1, None).unwrap();
        assert_eq!(page.skipped_corrupt, 1);
        let cursor = page.next_cursor.expect("good row is on the next page");
        let page2 = db
            .list_playback_progress_page(profile.id, 1, Some(&cursor))
            .unwrap();
        assert_eq!(page2.entries.len(), 1);
        assert_eq!(page2.entries[0].media.title, "Good");
    }

    #[test]
    fn uninstall_extension_is_atomic() {
        // DB-10: if the final delete fails, settings/cache must
        // not already be gone.
        let (mut db, _profile) = setup();
        let ext = InstalledExtension::new("org.example.meta", "Example", "1.0.0", NOW);
        db.install_extension(&ext).unwrap();
        db.set_extension_setting(&ext.id, "k", &json!("v"), NOW)
            .unwrap();
        let key = format!("meta:v1|{}:{}|movie|9:tt0000001", ext.id.len(), ext.id);
        db.put_cached_metadata(&key, &json!({}), NOW, NOW + 10_000)
            .unwrap();
        db.connection_mut()
            .execute_batch(
                "CREATE TRIGGER fail_uninstall BEFORE DELETE ON installed_extensions \
                 BEGIN SELECT RAISE(ABORT, 'no'); END",
            )
            .unwrap();
        assert!(db.uninstall_extension(&ext.id).is_err());
        assert_eq!(db.list_installed_extensions().unwrap().len(), 1);
        assert!(
            db.get_extension_setting(&ext.id, "k").unwrap().is_some(),
            "settings must survive a failed uninstall"
        );
        assert!(
            db.get_cached_metadata(&key, NOW).unwrap().is_some(),
            "cache must survive a failed uninstall"
        );
    }

    // ---- Media provenance (v6) -------------------------------------------

    fn provenance(
        media_id: &MediaId,
        addon_id: Option<&str>,
        source_kind: MediaProvenanceSourceKind,
        updated_at: i64,
    ) -> MediaProvenance {
        MediaProvenance {
            media_id: media_id.clone(),
            addon_id: addon_id.map(str::to_owned),
            source_kind,
            locked: false,
            updated_at,
        }
    }

    fn locked_provenance(db: &Database, media_id: &MediaId) -> Vec<MediaProvenance> {
        db.list_media_provenance(media_id)
            .unwrap()
            .into_iter()
            .filter(|row| row.locked)
            .collect()
    }

    #[test]
    fn provenance_upsert_list_round_trip_and_freshness_is_monotonic() {
        let (db, _profile) = setup();
        let item = movie("tt0000001", "One");
        db.upsert_media_item(&item, NOW).unwrap();
        let catalog = provenance(
            &item.id,
            Some("org.example.a"),
            MediaProvenanceSourceKind::AddonCatalog,
            NOW,
        );
        let manual = provenance(&item.id, None, MediaProvenanceSourceKind::Manual, NOW + 10);
        db.upsert_media_provenance(&catalog).unwrap();
        db.upsert_media_provenance(&manual).unwrap();

        // Newest attribution first when nothing is locked.
        assert_eq!(
            db.list_media_provenance(&item.id).unwrap(),
            vec![manual.clone(), catalog.clone()]
        );
        // A title with no attribution (or no such title) lists empty.
        assert!(db
            .list_media_provenance(&MediaId::imdb("tt9999999").unwrap())
            .unwrap()
            .is_empty());

        // Re-recording the same source confirms it in place — no
        // duplicate row — and freshness never regresses on a stale
        // replay, but does advance on a newer confirmation.
        let stale = provenance(
            &item.id,
            Some("org.example.a"),
            MediaProvenanceSourceKind::AddonCatalog,
            NOW - 500,
        );
        db.upsert_media_provenance(&stale).unwrap();
        let rows = db.list_media_provenance(&item.id).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.iter()
                .find(|row| row.source_kind == MediaProvenanceSourceKind::AddonCatalog)
                .unwrap()
                .updated_at,
            NOW
        );
        let fresh = provenance(
            &item.id,
            Some("org.example.a"),
            MediaProvenanceSourceKind::AddonCatalog,
            NOW + 20,
        );
        db.upsert_media_provenance(&fresh).unwrap();
        assert_eq!(db.list_media_provenance(&item.id).unwrap()[0], fresh);
    }

    #[test]
    fn provenance_upsert_never_sets_or_clears_the_lock() {
        let (db, _profile) = setup();
        let item = movie("tt0000001", "One");
        db.upsert_media_item(&item, NOW).unwrap();
        // Even a record claiming locked=true lands unlocked: the pin
        // changes only through lock/unlock, so a metadata refresh
        // re-recording attribution can neither steal nor drop it.
        let mut claiming_lock = provenance(
            &item.id,
            Some("org.example.a"),
            MediaProvenanceSourceKind::AddonMeta,
            NOW,
        );
        claiming_lock.locked = true;
        db.upsert_media_provenance(&claiming_lock).unwrap();
        assert!(locked_provenance(&db, &item.id).is_empty());

        assert!(db
            .lock_media_provenance(
                &item.id,
                Some("org.example.a"),
                MediaProvenanceSourceKind::AddonMeta,
            )
            .unwrap());
        let refresh = provenance(
            &item.id,
            Some("org.example.a"),
            MediaProvenanceSourceKind::AddonMeta,
            NOW + 10,
        );
        db.upsert_media_provenance(&refresh).unwrap();
        let locked = locked_provenance(&db, &item.id);
        assert_eq!(locked.len(), 1);
        assert_eq!(locked[0].updated_at, NOW + 10);
    }

    #[test]
    fn provenance_upsert_rejects_mismatched_addon_pairing_and_missing_media() {
        let (db, _profile) = setup();
        let item = movie("tt0000001", "One");
        db.upsert_media_item(&item, NOW).unwrap();
        for bad in [
            // Addon source without an addon.
            provenance(&item.id, None, MediaProvenanceSourceKind::AddonCatalog, NOW),
            provenance(
                &item.id,
                Some(""),
                MediaProvenanceSourceKind::AddonMeta,
                NOW,
            ),
            provenance(
                &item.id,
                Some("  "),
                MediaProvenanceSourceKind::AddonMeta,
                NOW,
            ),
            // Non-addon source inventing an addon.
            provenance(
                &item.id,
                Some("org.example.a"),
                MediaProvenanceSourceKind::Manual,
                NOW,
            ),
            provenance(
                &item.id,
                Some(""),
                MediaProvenanceSourceKind::LocalLibrary,
                NOW,
            ),
        ] {
            assert!(
                matches!(
                    db.upsert_media_provenance(&bad),
                    Err(DbError::InvalidData(_))
                ),
                "pairing must be rejected: {bad:?}"
            );
        }
        assert!(db.list_media_provenance(&item.id).unwrap().is_empty());

        // Attribution for a title that is not in the library is a
        // referential mistake, reported via the foreign key.
        let missing = provenance(
            &MediaId::imdb("tt9999999").unwrap(),
            None,
            MediaProvenanceSourceKind::Manual,
            NOW,
        );
        assert!(matches!(
            db.upsert_media_provenance(&missing),
            Err(DbError::Sqlite(_))
        ));
    }

    #[test]
    fn provenance_lock_switch_and_failed_lock_keeps_existing_pin() {
        let (db, _profile) = setup();
        let item = movie("tt0000001", "One");
        db.upsert_media_item(&item, NOW).unwrap();
        for addon in ["org.example.a", "org.example.b"] {
            db.upsert_media_provenance(&provenance(
                &item.id,
                Some(addon),
                MediaProvenanceSourceKind::AddonMeta,
                NOW,
            ))
            .unwrap();
        }
        assert!(db
            .lock_media_provenance(
                &item.id,
                Some("org.example.a"),
                MediaProvenanceSourceKind::AddonMeta,
            )
            .unwrap());
        // Switching the pin moves it; exactly one row stays locked,
        // and the locked row lists first.
        assert!(db
            .lock_media_provenance(
                &item.id,
                Some("org.example.b"),
                MediaProvenanceSourceKind::AddonMeta,
            )
            .unwrap());
        let rows = db.list_media_provenance(&item.id).unwrap();
        assert_eq!(rows[0].addon_id.as_deref(), Some("org.example.b"));
        assert!(rows[0].locked);
        assert_eq!(locked_provenance(&db, &item.id).len(), 1);
        // Re-locking the pinned row is an idempotent success.
        assert!(db
            .lock_media_provenance(
                &item.id,
                Some("org.example.b"),
                MediaProvenanceSourceKind::AddonMeta,
            )
            .unwrap());

        // Locking a source that was never recorded reports false
        // and must not drop the existing pin on the way.
        assert!(!db
            .lock_media_provenance(
                &item.id,
                Some("org.example.missing"),
                MediaProvenanceSourceKind::AddonMeta,
            )
            .unwrap());
        assert_eq!(
            locked_provenance(&db, &item.id)[0].addon_id.as_deref(),
            Some("org.example.b")
        );
        // An invalid pairing is an error, and also leaves the pin.
        assert!(db
            .lock_media_provenance(&item.id, None, MediaProvenanceSourceKind::AddonMeta)
            .is_err());
        assert_eq!(locked_provenance(&db, &item.id).len(), 1);
    }

    #[test]
    fn provenance_lock_switch_rolls_back_as_one_transaction() {
        let (mut db, _profile) = setup();
        let item = movie("tt0000001", "One");
        db.upsert_media_item(&item, NOW).unwrap();
        for addon in ["org.example.a", "org.example.b"] {
            db.upsert_media_provenance(&provenance(
                &item.id,
                Some(addon),
                MediaProvenanceSourceKind::AddonMeta,
                NOW,
            ))
            .unwrap();
        }
        db.lock_media_provenance(
            &item.id,
            Some("org.example.a"),
            MediaProvenanceSourceKind::AddonMeta,
        )
        .unwrap();
        // Fail the second half of the switch (pinning B) after the
        // first half (unpinning A) has run: the whole switch must
        // roll back, leaving A pinned rather than nothing pinned.
        db.connection_mut()
            .execute_batch(
                "CREATE TRIGGER fail_provenance_lock \
                 BEFORE UPDATE OF locked ON media_provenance \
                 WHEN NEW.locked = 1 \
                 BEGIN SELECT RAISE(ABORT, 'no'); END",
            )
            .unwrap();
        assert!(db
            .lock_media_provenance(
                &item.id,
                Some("org.example.b"),
                MediaProvenanceSourceKind::AddonMeta,
            )
            .is_err());
        let locked = locked_provenance(&db, &item.id);
        assert_eq!(locked.len(), 1);
        assert_eq!(locked[0].addon_id.as_deref(), Some("org.example.a"));
    }

    #[test]
    fn provenance_unlock_only_unpins_its_target() {
        let (db, _profile) = setup();
        let item = movie("tt0000001", "One");
        db.upsert_media_item(&item, NOW).unwrap();
        for addon in ["org.example.a", "org.example.b"] {
            db.upsert_media_provenance(&provenance(
                &item.id,
                Some(addon),
                MediaProvenanceSourceKind::AddonMeta,
                NOW,
            ))
            .unwrap();
        }
        db.lock_media_provenance(
            &item.id,
            Some("org.example.a"),
            MediaProvenanceSourceKind::AddonMeta,
        )
        .unwrap();
        // Unlocking an unpinned (or unrecorded) source changes
        // nothing and reports false; the pin stays.
        assert!(!db
            .unlock_media_provenance(
                &item.id,
                Some("org.example.b"),
                MediaProvenanceSourceKind::AddonMeta,
            )
            .unwrap());
        assert!(!db
            .unlock_media_provenance(
                &item.id,
                Some("org.example.missing"),
                MediaProvenanceSourceKind::AddonMeta,
            )
            .unwrap());
        assert_eq!(locked_provenance(&db, &item.id).len(), 1);
        // Unlocking the pinned source unpins it, once.
        assert!(db
            .unlock_media_provenance(
                &item.id,
                Some("org.example.a"),
                MediaProvenanceSourceKind::AddonMeta,
            )
            .unwrap());
        assert!(locked_provenance(&db, &item.id).is_empty());
        assert!(!db
            .unlock_media_provenance(
                &item.id,
                Some("org.example.a"),
                MediaProvenanceSourceKind::AddonMeta,
            )
            .unwrap());
        // Attribution itself survives unlocking.
        assert_eq!(db.list_media_provenance(&item.id).unwrap().len(), 2);
    }

    #[test]
    fn provenance_purge_by_addon_is_exact_and_rejects_empty_id() {
        let (db, _profile) = setup();
        let one = movie("tt0000001", "One");
        let two = movie("tt0000002", "Two");
        db.upsert_media_item(&one, NOW).unwrap();
        db.upsert_media_item(&two, NOW).unwrap();
        for (item, addon, kind) in [
            (
                &one,
                Some("org.example.a"),
                MediaProvenanceSourceKind::AddonCatalog,
            ),
            (
                &one,
                Some("org.example.a"),
                MediaProvenanceSourceKind::AddonMeta,
            ),
            (
                &two,
                Some("org.example.a"),
                MediaProvenanceSourceKind::AddonMeta,
            ),
            (
                &one,
                Some("org.example.b"),
                MediaProvenanceSourceKind::AddonMeta,
            ),
            (&one, None, MediaProvenanceSourceKind::Manual),
            (&two, None, MediaProvenanceSourceKind::LocalLibrary),
        ] {
            db.upsert_media_provenance(&provenance(&item.id, addon, kind, NOW))
                .unwrap();
        }
        // Even the pinned row goes when its addon is purged: purge
        // is the explicit selective-erasure path (P-8).
        db.lock_media_provenance(
            &one.id,
            Some("org.example.a"),
            MediaProvenanceSourceKind::AddonMeta,
        )
        .unwrap();

        // The empty id is how non-addon rows are stored; purging it
        // must never become "delete every manual/local row".
        assert!(matches!(
            db.purge_media_provenance_by_addon(""),
            Err(DbError::InvalidData(_))
        ));
        assert_eq!(db.list_media_provenance(&one.id).unwrap().len(), 4);

        assert_eq!(
            db.purge_media_provenance_by_addon("org.example.a").unwrap(),
            3
        );
        let remaining = db.list_media_provenance(&one.id).unwrap();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().all(|row| !row.locked));
        assert_eq!(db.list_media_provenance(&two.id).unwrap().len(), 1);
        // Purging again (or an unknown addon) is a no-op.
        assert_eq!(
            db.purge_media_provenance_by_addon("org.example.a").unwrap(),
            0
        );
        assert_eq!(
            db.purge_media_provenance_by_addon("org.example.unknown")
                .unwrap(),
            0
        );
    }

    #[test]
    fn provenance_orphans_are_addon_rows_whose_addon_is_not_installed() {
        let (db, _profile) = setup();
        let one = movie("tt0000001", "One");
        let two = movie("tt0000002", "Two");
        db.upsert_media_item(&one, NOW).unwrap();
        db.upsert_media_item(&two, NOW).unwrap();
        // B is installed but disabled: still installed, not orphaned.
        let ext_b = InstalledExtension::new("org.example.b", "B", "1.0.0", NOW);
        db.install_extension(&ext_b).unwrap();
        db.set_extension_enabled(&ext_b.id, false, NOW).unwrap();
        for (item, addon, kind) in [
            (
                &two,
                Some("org.example.a"),
                MediaProvenanceSourceKind::AddonMeta,
            ),
            (
                &one,
                Some("org.example.a"),
                MediaProvenanceSourceKind::AddonCatalog,
            ),
            (
                &one,
                Some("org.example.b"),
                MediaProvenanceSourceKind::AddonMeta,
            ),
            (&one, None, MediaProvenanceSourceKind::Manual),
            (&two, None, MediaProvenanceSourceKind::LocalLibrary),
        ] {
            db.upsert_media_provenance(&provenance(&item.id, addon, kind, NOW))
                .unwrap();
        }

        // Only A's rows, deterministically ordered by media.
        let orphans = db.list_orphaned_media_provenance().unwrap();
        assert_eq!(orphans.len(), 2);
        assert!(orphans
            .iter()
            .all(|row| row.addon_id.as_deref() == Some("org.example.a")));
        assert_eq!(orphans[0].media_id, one.id);
        assert_eq!(orphans[1].media_id, two.id);

        // Uninstalling B orphans its attribution instead of erasing
        // it, so it can still be named and selectively purged (P-8).
        assert!(db.uninstall_extension(&ext_b.id).unwrap());
        let orphans = db.list_orphaned_media_provenance().unwrap();
        assert_eq!(orphans.len(), 3);
        assert!(orphans
            .iter()
            .any(|row| row.addon_id.as_deref() == Some("org.example.b")));
    }

    #[test]
    fn provenance_list_skips_corrupt_rows() {
        let (mut db, _profile) = setup();
        let item = movie("tt0000001", "One");
        db.upsert_media_item(&item, NOW).unwrap();
        db.upsert_media_provenance(&provenance(
            &item.id,
            None,
            MediaProvenanceSourceKind::Manual,
            NOW,
        ))
        .unwrap();
        // Wrong-typed updated_at (SQLite affinity lets text in):
        // one corrupt row must not hide the readable attribution.
        db.connection_mut()
            .execute(
                "INSERT INTO media_provenance VALUES \
                 ('imdb', 'tt0000001', 'org.example.a', 'addon_meta', 0, 'soon')",
                [],
            )
            .unwrap();
        let rows = db.list_media_provenance(&item.id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source_kind, MediaProvenanceSourceKind::Manual);
        // The orphan scan isolates corruption the same way.
        assert!(db.list_orphaned_media_provenance().unwrap().is_empty());
    }
}
