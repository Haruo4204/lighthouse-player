//! SQLite persistence for Lighthouse.
//!
//! # Why rusqlite (synchronous, bundled)?
//!
//! - **Sync API fits local SQLite.** Every query here is a local file
//!   operation measured in microseconds-to-milliseconds; wrapping it in
//!   async would add a runtime dependency and `spawn_blocking` ceremony
//!   for no benefit. Callers on an async runtime can run repository calls
//!   on a blocking thread / dedicated DB thread if they ever get slow.
//! - **Bundled SQLite** (`bundled` feature) compiles SQLite from source
//!   into the binary, so the Windows build doesn't depend on a system
//!   `sqlite3.dll` being present or new enough, and every platform runs
//!   the exact same SQLite version.
//!
//! # Conventions
//!
//! - Schema changes go through versioned migrations keyed on
//!   `PRAGMA user_version` (see [`migrations`]); opening a database always
//!   migrates it to the current version first.
//! - Timestamps are Unix seconds passed in by the caller (`now` /
//!   `updated_at` parameters) instead of read from the clock internally,
//!   which keeps behavior deterministic and testable.
//! - **Opening is not proof of health, but damage is announced.**
//!   [`Database::open`] runs a cheap health check (`PRAGMA
//!   quick_check` + `foreign_key_check`) and records any problem in
//!   [`Database::health_issue`] (also logged at error level), yet
//!   still opens a damaged database: refusing would make
//!   [`Database::restore_from`] — the recovery path — unreachable.
//!   Callers should surface `health_issue()` to the user (e.g. a
//!   "database is damaged, restore a backup?" banner) instead of
//!   letting corruption surface as scattered per-feature errors.
//!   [`Database::verify`] remains the full check (integrity +
//!   foreign keys + exact schema + stored-value types).
//! - **Copying the `.db` file alone is not a backup while the app
//!   runs.** The database is in WAL mode: recently committed data
//!   may live only in the `-wal` sidecar, so a lone `.db` copy can
//!   open as a valid but silently stale/empty library. Use
//!   [`Database::backup_to`] for a consistent standalone copy, or
//!   [`Database::checkpoint`] / [`Database::close`] first — a clean
//!   shutdown (including plain `drop`) checkpoints and truncates
//!   the WAL, after which the single file is complete.
//! - Media identity is the composite `(provider, external_id)` pair from
//!   [`lighthouse_core::MediaId`], and under the ID-alias model the
//!   *requested* ID is the library key (see
//!   [`lighthouse_core::MediaIdentity`] and
//!   `Database::upsert_media_item_for_request`): a differing ID claimed
//!   by a metadata response is an alias, never a key, so favorites and
//!   progress keyed by the requested ID survive re-fetches.

mod backup;
mod error;
pub mod migrations;
mod models;
mod repositories;
mod smart_collections;
mod statistics;
mod subtitle_sync;
mod transaction;

pub use backup::{
    DatabaseHealthReport, DatabaseHealthStatus, DatabaseRecoveryAction, QuarantineReport,
    SnapshotRetentionReport,
};
pub use error::{DbError, Result};
pub use models::{
    ClearHistoryReport, ContinueWatchingDismissal, ContinueWatchingItem, Download, DownloadStatus,
    ExtensionErrorKind, ExtensionHealth, InstalledExtension, PlaybackProgressCursor,
    PlaybackProgressEntry, PlaybackProgressPage, PlaybackRecord, RestoreReport, SmartCollection,
};
pub use repositories::{
    progress_write_regresses, MediaProvenance, MediaProvenanceSourceKind,
    CACHED_METADATA_MAX_BYTES, CACHED_METADATA_PURGE_INTERVAL_BYTES,
    EXTENSION_HEALTH_MAX_CONSECUTIVE_FAILURES, EXTENSION_MANIFEST_JSON_MAX_BYTES,
    EXTENSION_SETTING_VALUE_MAX_BYTES, PLAYBACK_PROGRESS_PAGE_MAX,
};
pub use subtitle_sync::SubtitleSyncRecord;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use lighthouse_core::{ErasureIntent, ErasureTarget};
use rusqlite::Connection;
use uuid::Uuid;

/// Handle to the application database.
///
/// Owns a single SQLite connection. SQLite connections are not `Sync`;
/// share a `Database` between threads behind a mutex, or open one
/// connection per thread against the same file (WAL mode allows
/// concurrent readers with one writer).
pub struct Database {
    conn: Connection,
    /// Damage found by the open-time health check (DB-5), if any.
    /// `None` means quick_check + foreign_key_check passed at
    /// open (or after the last successful restore).
    health_issue: Option<String>,
    /// Key+payload bytes written via `put_cached_metadata` since
    /// the last amortized bound purge (T15-2). Per-handle: with
    /// several handles on one file the 64 MiB bound is soft by up
    /// to one purge interval per extra handle between purges.
    cached_metadata_bytes_since_purge: Cell<i64>,
}

impl Database {
    /// Opens (creating if needed) the database at `path`, applies pragmas,
    /// and runs pending migrations. Parent directories are created.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        Self::from_connection(conn)
    }

    /// Opens a private in-memory database (tests, previews). Same schema
    /// and pragmas as a file database, minus WAL (meaningless in memory).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn)
    }

    fn from_connection(mut conn: Connection) -> Result<Self> {
        apply_pragmas(&conn)?;
        migrations::migrate(&mut conn)?;
        // user_version alone is not proof of a usable database:
        // fail at open unless the schema exactly matches the
        // migrations (columns/PK/FK/indexes, no foreign objects).
        migrations::verify_schema(&conn, migrations::CURRENT_VERSION)?;
        // DB-5: announce damage at open instead of letting it
        // surface as scattered per-feature errors — but do not
        // refuse to open, or restore_from recovery over a damaged
        // live database (DB-4) would be unreachable.
        let health_issue = backup::quick_health_issue(&conn);
        if let Some(issue) = &health_issue {
            tracing::error!(
                issue = %issue,
                "database opened with a health problem;                  restoring a backup is recommended"
            );
        }
        Ok(Self {
            conn,
            health_issue,
            cached_metadata_bytes_since_purge: Cell::new(0),
        })
    }

    /// Current schema version of the opened database.
    pub fn schema_version(&self) -> Result<i64> {
        migrations::schema_version(&self.conn)
    }

    /// Damage found by the health check at open (`PRAGMA
    /// quick_check` + `foreign_key_check`), or `None` if the
    /// database passed. Refreshed after a restore attempt.
    ///
    /// A `Some` here means the database opened (so recovery via
    /// [`Database::restore_from`] stays reachable) but is damaged:
    /// surface it to the user promptly rather than letting queries
    /// fail one feature at a time. This is the cheap check; the
    /// full one is [`Database::verify`].
    pub fn health_issue(&self) -> Option<&str> {
        self.health_issue.as_deref()
    }

    /// Re-runs the cheap health check and updates
    /// [`Database::health_issue`]. Used after restore, whose whole
    /// point is replacing a damaged database with a healthy one.
    pub(crate) fn refresh_health_issue(&mut self) {
        self.health_issue = backup::quick_health_issue(&self.conn);
    }

    /// Checkpoints the WAL into the main database file and
    /// truncates it, so the `.db` file alone is a complete,
    /// current copy (DB-9). Errors if a transaction is open or
    /// another connection is actively reading/writing (the
    /// checkpoint could not complete); retry when idle. A no-op
    /// success for in-memory databases.
    pub fn checkpoint(&self) -> Result<()> {
        if !self.conn.is_autocommit() {
            return Err(DbError::InvalidData(
                "cannot checkpoint while a transaction is open".into(),
            ));
        }
        let busy: i64 = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        if busy != 0 {
            return Err(DbError::InvalidData(
                "checkpoint incomplete: database is busy".into(),
            ));
        }
        Ok(())
    }

    /// Clean shutdown: checkpoint/truncate the WAL (DB-9), then
    /// close the connection. After `close` returns `Ok`, copying
    /// the single `.db` file copies the whole library. Plain
    /// `drop` does the same checkpoint best-effort; `close` is
    /// the form that reports failure.
    pub fn close(self) -> Result<()> {
        self.checkpoint()
        // `self` drops here, closing the connection.
    }

    /// Borrow the underlying connection for queries this crate doesn't
    /// wrap. Prefer the repository methods where they exist.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Mutably borrow the underlying connection (e.g. for transactions
    /// spanning several repository calls' worth of raw SQL).
    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Executes an [`ErasureIntent`] against the database (PRIV-1):
    /// the backend half of Settings → Privacy and of
    /// `clear_history_on_exit`. Steps run in
    /// [`ErasureIntent::plan`] order (tokens first), each in its
    /// own transaction, and a failed step is reported in the
    /// returned [`ErasureReport`] without skipping the rest.
    /// `profile_id` scopes the history rows (`None` = every
    /// profile); tokens and cache rows are app-wide either way.
    /// `now` stamps extensions left unconfigured by token erasure.
    ///
    /// Residue matrix (PRIV-2) — what each target deletes here:
    ///
    /// - `AddonTokens`: every `extension_settings` row, every
    ///   `extension_health` row (reachability of a token-bearing
    ///   endpoint is that endpoint's residue), every
    ///   `cached_metadata` row (payloads may carry signed stream
    ///   URLs minted under a token), and the token-bearing
    ///   `manifest_url` / `transport_url` / `manifest_json` nulled
    ///   on every installed extension, which is also disabled.
    ///   The install record itself survives, unconfigured.
    /// - `WatchHistory`: the profile's `watch_history`,
    ///   `playback_progress`, `continue_watching_dismissals`, and
    ///   `subtitle_sync_prefs`, plus every `cached_metadata` row
    ///   (search/catalog/stream payloads are history residue and
    ///   regenerable; prefix-matching them would silently miss
    ///   future key versions).
    /// - `SearchHistory`: every `cached_metadata` row. The
    ///   in-memory recent searches are the app's to clear, so the
    ///   step reports [`ErasureStepOutcome::AppActionRequired`].
    /// - `CachedMetadata`: every `cached_metadata` row.
    /// - `ImageCache`: artwork files live outside the database;
    ///   nothing is deleted here and the step reports
    ///   [`ErasureStepOutcome::AppActionRequired`] for the app's
    ///   file-cache clear.
    ///
    /// Library data is not an erasure target and survives:
    /// `media_items` (titles, poster/backdrop URLs), favorites,
    /// collections, downloads, profiles, and preferences. Sibling
    /// snapshot files (pre-migration / pre-restore / quarantine
    /// `.bak`s) are full database copies: they are *inventoried*
    /// in the report, never deleted here — deleting recovery
    /// snapshots is a separate, explicit decision — so a
    /// non-empty inventory means the erasure is not yet complete
    /// and UI copy must say so.
    ///
    /// After the steps, a non-empty intent with at least one
    /// database target runs `VACUUM` and a truncating WAL
    /// checkpoint (on top of the always-on `secure_delete`), so
    /// erased bytes — including pages freed before `secure_delete`
    /// existed — are absent from the database and WAL files, and
    /// the file shrinks visibly. This is "removed from the app
    /// and its database", not a forensic/SSD guarantee.
    ///
    /// Must not be called inside an open transaction (VACUUM
    /// cannot run in one); if it is, database steps report
    /// `Failed` and nothing is deleted.
    pub fn execute_erasure(
        &self,
        intent: &ErasureIntent,
        profile_id: Option<Uuid>,
        now: i64,
    ) -> ErasureReport {
        let in_transaction = !self.conn.is_autocommit();
        let mut steps = Vec::new();
        for target in intent.plan() {
            if target == ErasureTarget::ImageCache {
                steps.push(ErasureStepReport::app_action_required(target, 0));
                continue;
            }
            if in_transaction {
                steps.push(ErasureStepReport::failed(
                    target,
                    "erasure cannot run inside an open transaction".to_owned(),
                ));
                continue;
            }
            let outcome = self.transaction(|db| db.erase_target(target, profile_id, now));
            steps.push(match outcome {
                Ok((rows_deleted, extensions_unconfigured))
                    if target == ErasureTarget::SearchHistory =>
                {
                    ErasureStepReport {
                        target,
                        outcome: ErasureStepOutcome::AppActionRequired,
                        rows_deleted,
                        extensions_unconfigured,
                        error: None,
                    }
                }
                Ok((rows_deleted, extensions_unconfigured)) => ErasureStepReport {
                    target,
                    outcome: ErasureStepOutcome::Completed,
                    rows_deleted,
                    extensions_unconfigured,
                    error: None,
                },
                Err(err) => ErasureStepReport::failed(target, err.to_string()),
            });
        }

        let vacuum = if intent.is_empty() {
            ErasureVacuumOutcome::NotRunEmptyIntent
        } else if intent
            .plan()
            .iter()
            .all(|target| *target == ErasureTarget::ImageCache)
        {
            ErasureVacuumOutcome::NotRunNoDatabaseTarget
        } else if in_transaction {
            ErasureVacuumOutcome::Failed("VACUUM cannot run inside an open transaction".to_owned())
        } else {
            match self
                .conn
                .execute_batch("VACUUM")
                .map_err(DbError::from)
                .and_then(|()| self.checkpoint())
            {
                Ok(()) => ErasureVacuumOutcome::Completed,
                Err(err) => ErasureVacuumOutcome::Failed(err.to_string()),
            }
        };

        let (snapshots_remaining, snapshot_inventory_error) =
            match self.erasure_snapshot_inventory() {
                Ok(snapshots) => (snapshots, None),
                Err(err) => (Vec::new(), Some(err.to_string())),
            };
        ErasureReport {
            steps,
            vacuum,
            snapshots_remaining,
            snapshot_inventory_error,
        }
    }

    /// One erasure step's deletions. Returns `(rows_deleted,
    /// extensions_unconfigured)`; runs inside the caller's
    /// per-step transaction. See [`Self::execute_erasure`] for
    /// the residue matrix.
    fn erase_target(
        &self,
        target: ErasureTarget,
        profile_id: Option<Uuid>,
        now: i64,
    ) -> Result<(usize, usize)> {
        let clear_cache = || self.conn.execute("DELETE FROM cached_metadata", []);
        match target {
            ErasureTarget::AddonTokens => {
                let settings = self.conn.execute("DELETE FROM extension_settings", [])?;
                let health = self.conn.execute("DELETE FROM extension_health", [])?;
                let cache = clear_cache()?;
                let unconfigured = self.conn.execute(
                    "UPDATE installed_extensions \
                     SET manifest_url = NULL, transport_url = NULL, \
                         manifest_json = NULL, enabled = 0, updated_at = ?1 \
                     WHERE manifest_url IS NOT NULL \
                        OR transport_url IS NOT NULL \
                        OR manifest_json IS NOT NULL",
                    rusqlite::params![now],
                )?;
                Ok((settings + health + cache, unconfigured))
            }
            ErasureTarget::WatchHistory => {
                let mut rows = 0;
                for table in [
                    "watch_history",
                    "playback_progress",
                    "continue_watching_dismissals",
                    "subtitle_sync_prefs",
                ] {
                    rows += match profile_id {
                        Some(profile_id) => self.conn.execute(
                            &format!("DELETE FROM {table} WHERE profile_id = ?1"),
                            rusqlite::params![profile_id.to_string()],
                        )?,
                        None => self.conn.execute(&format!("DELETE FROM {table}"), [])?,
                    };
                }
                rows += clear_cache()?;
                Ok((rows, 0))
            }
            ErasureTarget::SearchHistory | ErasureTarget::CachedMetadata => Ok((clear_cache()?, 0)),
            // Handled by the app; never reaches here.
            ErasureTarget::ImageCache => Ok((0, 0)),
        }
    }

    /// Inventories this database's sibling snapshot files —
    /// pre-migration (`<db>.pre-v<from>-to-v<to>-*.bak`),
    /// pre-restore (`<db>.pre-restore-*.bak`, including
    /// `.unverified.bak`), and quarantine (`<db>.quarantine-*.bak`)
    /// copies, plus their `-wal`/`-shm` sidecars — sorted by
    /// path. These are full copies of tokens and history, so
    /// they belong in every erasure/uninstall inventory
    /// (PRIV-1/PRIV-3); foreign `.bak` files are never claimed.
    /// Empty for in-memory databases. Listing only: nothing is
    /// deleted or followed (a symlinked snapshot is reported,
    /// not resolved).
    pub fn erasure_snapshot_inventory(&self) -> Result<Vec<ErasureSnapshot>> {
        let Some(path) = self
            .conn
            .path()
            .filter(|path| !path.is_empty() && *path != ":memory:")
        else {
            return Ok(Vec::new());
        };
        let path = Path::new(path);
        let Some(file_name) = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            return Ok(Vec::new());
        };
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let mut snapshots = Vec::new();
        for entry in std::fs::read_dir(&parent)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(kind) = snapshot_kind(&file_name, &name) else {
                continue;
            };
            let metadata = std::fs::symlink_metadata(entry.path())?;
            if !metadata.is_file() && !metadata.file_type().is_symlink() {
                continue;
            }
            snapshots.push(ErasureSnapshot {
                path: entry.path(),
                kind,
                bytes: metadata.len(),
            });
        }
        snapshots.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(snapshots)
    }
}

/// Classifies a sibling file name as one of this database's
/// snapshots, or `None` for anything foreign.
fn snapshot_kind(db_file_name: &str, name: &str) -> Option<ErasureSnapshotKind> {
    let rest = name.strip_prefix(db_file_name)?.strip_prefix('.')?;
    let is_snapshot_file = [".bak", ".bak-wal", ".bak-shm"]
        .iter()
        .any(|suffix| rest.ends_with(suffix));
    if !is_snapshot_file {
        return None;
    }
    if rest.starts_with("pre-v") && rest.contains("-to-v") {
        Some(ErasureSnapshotKind::PreMigration)
    } else if rest.starts_with("pre-restore-") {
        Some(ErasureSnapshotKind::PreRestore)
    } else if rest.starts_with("quarantine-") {
        Some(ErasureSnapshotKind::Quarantine)
    } else {
        None
    }
}

/// Outcome of one [`Database::execute_erasure`] step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErasureStepOutcome {
    /// The database portion is fully deleted.
    Completed,
    /// The database portion is deleted (or, for artwork, there is
    /// none), but the app must still act — clear in-memory recent
    /// searches / the artwork file cache — before claiming the
    /// target erased.
    AppActionRequired,
    /// The step failed and was rolled back; later steps still ran.
    Failed,
}

/// Per-target result of [`Database::execute_erasure`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErasureStepReport {
    /// Target this step ran for.
    pub target: ErasureTarget,
    /// How the step ended.
    pub outcome: ErasureStepOutcome,
    /// Rows deleted by this step (cache rows are attributed to
    /// the first step that clears them).
    pub rows_deleted: usize,
    /// Extensions left installed-but-unconfigured (token step).
    pub extensions_unconfigured: usize,
    /// Failure detail when `outcome` is `Failed`. Contains no
    /// erased values — only the storage error.
    pub error: Option<String>,
}

impl ErasureStepReport {
    fn app_action_required(target: ErasureTarget, rows_deleted: usize) -> Self {
        Self {
            target,
            outcome: ErasureStepOutcome::AppActionRequired,
            rows_deleted,
            extensions_unconfigured: 0,
            error: None,
        }
    }

    fn failed(target: ErasureTarget, error: String) -> Self {
        Self {
            target,
            outcome: ErasureStepOutcome::Failed,
            rows_deleted: 0,
            extensions_unconfigured: 0,
            error: Some(error),
        }
    }
}

/// Whether the post-erasure `VACUUM` + WAL checkpoint ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErasureVacuumOutcome {
    /// `VACUUM` and the truncating checkpoint both succeeded:
    /// erased bytes are absent from the database/WAL files.
    Completed,
    /// Empty intent: nothing to scrub, deliberately no `VACUUM`.
    NotRunEmptyIntent,
    /// Only non-database targets (artwork): nothing to scrub.
    NotRunNoDatabaseTarget,
    /// `VACUUM` or the checkpoint failed; deleted rows are gone
    /// logically (and `secure_delete`-zeroed), but the file was
    /// not rebuilt. Detail carries no erased values.
    Failed(String),
}

/// Which snapshot family a sibling `.bak` belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErasureSnapshotKind {
    /// Written before a schema migration.
    PreMigration,
    /// Written before a backup restore.
    PreRestore,
    /// A quarantined corrupt database kept for recovery.
    Quarantine,
}

/// One sibling snapshot file (or its `-wal`/`-shm` sidecar) that
/// still holds a full copy of pre-erasure data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErasureSnapshot {
    /// Path next to the database file.
    pub path: PathBuf,
    /// Snapshot family.
    pub kind: ErasureSnapshotKind,
    /// Size in bytes at inventory time.
    pub bytes: u64,
}

/// Typed result of [`Database::execute_erasure`]: every step, the
/// vacuum, and the snapshot inventory, so UI copy can claim
/// exactly what happened — no more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErasureReport {
    /// One entry per target, in execution (plan) order.
    pub steps: Vec<ErasureStepReport>,
    /// Post-erasure vacuum/checkpoint outcome.
    pub vacuum: ErasureVacuumOutcome,
    /// Snapshot files still holding pre-erasure copies. They are
    /// inventoried, not deleted; while this is non-empty the
    /// erasure must not be described as complete.
    pub snapshots_remaining: Vec<ErasureSnapshot>,
    /// Why the snapshot inventory could not be taken, if it
    /// couldn't (then `snapshots_remaining` is empty but unknown,
    /// not proof of absence).
    pub snapshot_inventory_error: Option<String>,
}

impl ErasureReport {
    /// Total rows deleted across all steps.
    pub fn rows_deleted(&self) -> usize {
        self.steps.iter().map(|step| step.rows_deleted).sum()
    }

    /// `true` only when every step completed in the database,
    /// the vacuum ran (or was legitimately not needed), the
    /// snapshot inventory succeeded, and no snapshot copies
    /// remain. Anything else — a failed step, pending app
    /// action, remaining snapshots — is not a complete erasure
    /// and UI copy must not claim otherwise.
    pub fn is_complete(&self) -> bool {
        self.steps
            .iter()
            .all(|step| step.outcome == ErasureStepOutcome::Completed)
            && matches!(
                self.vacuum,
                ErasureVacuumOutcome::Completed
                    | ErasureVacuumOutcome::NotRunEmptyIntent
                    | ErasureVacuumOutcome::NotRunNoDatabaseTarget
            )
            && self.snapshots_remaining.is_empty()
            && self.snapshot_inventory_error.is_none()
    }
}

impl Drop for Database {
    /// Best-effort WAL checkpoint on clean shutdown (DB-9), so
    /// the `.db` file left behind is complete without its `-wal`
    /// sidecar. Ignores failure (another connection still open,
    /// a transaction in flight, read-only file): the WAL remains
    /// valid and the next open replays it as usual.
    fn drop(&mut self) {
        let is_file =
            matches!(self.conn.path(), Some(path) if !path.is_empty() && path != ":memory:");
        if is_file && self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        }
    }
}

/// Per-connection pragmas, re-applied after a restore (the backup
/// API replaces database content, and journal mode is stored in
/// the file, so a restored backup could otherwise silently drop
/// the live database out of WAL).
pub(crate) fn apply_pragmas(conn: &Connection) -> Result<()> {
    // Busy timeout first: everything after it (journal-mode change,
    // migration) may contend with a racing opener and must wait
    // rather than fail immediately (DB-1).
    conn.busy_timeout(Duration::from_secs(5))?;
    // WAL: readers don't block the writer and vice versa — important
    // once the UI reads while playback progress is being written.
    // On an in-memory database this returns "memory" and is a no-op.
    // Switching journal mode needs an exclusive lock and reports
    // SQLITE_BUSY immediately (the busy handler does not cover it)
    // when a racing opener got there first, so retry briefly
    // instead of failing the second launch (DB-1).
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Ok(()) => break,
            Err(rusqlite::Error::SqliteFailure(err, _))
                if matches!(
                    err.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(err.into()),
        }
    }
    // Foreign keys are off by default in SQLite and must be enabled
    // per connection; without this the ON DELETE CASCADEs do nothing.
    conn.pragma_update(None, "foreign_keys", "ON")?;
    // NORMAL is the recommended durability/speed balance under WAL.
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    // PRIV-3: erasure must be physical, not just logical. With
    // secure_delete OFF (SQLite's default here), freed pages keep
    // their bytes, so a deleted addon token or watched title stays
    // recoverable with `strings` after a "successful" erasure.
    // ON zeroes deleted content as it is freed. The setting is
    // per-connection and not stored in the file, so it must be
    // re-applied on every open/restore — which this function is.
    // Cost: extra zeroing writes on delete/update; accepted for a
    // privacy-positioned local database. Note it cannot scrub
    // pages freed before this pragma existed, nor snapshot `.bak`
    // files; those need a VACUUM / snapshot inventory (PRIV-1).
    //
    // auto_vacuum was evaluated and deliberately NOT enabled: it
    // adds no privacy beyond secure_delete (freed content is
    // already zeroed; it only returns pages to the OS), it cannot
    // be switched on for an existing database from here (the
    // pragma is a no-op once tables exist unless followed by a
    // full VACUUM rebuild, so fresh and existing installs would
    // silently diverge), FULL truncates the file on every commit
    // (write amplification on frequent progress writes), and
    // INCREMENTAL does nothing without periodic incremental_vacuum
    // calls nobody makes. If file-size reclaim is wanted later,
    // an explicit VACUUM after an erasure intent is the honest,
    // visible place for it.
    conn.pragma_update(None, "secure_delete", "ON")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_in_memory_migrates_to_current_version() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.schema_version().unwrap(), migrations::CURRENT_VERSION);
    }

    #[test]
    fn migrate_is_idempotent() {
        let mut db = Database::open_in_memory().unwrap();
        // Running migrations again (as happens on every reopen) is a no-op
        // and must not error or recreate/drop anything.
        migrations::migrate(db.connection_mut()).unwrap();
        migrations::migrate(db.connection_mut()).unwrap();
        assert_eq!(db.schema_version().unwrap(), migrations::CURRENT_VERSION);

        let table_count: i64 = db
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' \
                 AND name NOT LIKE 'sqlite_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // 14 tables through v2, plus the v3 dismissal tombstone,
        // the v4 smart-collections table, the v5 subtitle-sync
        // table, the v6 media-provenance table, and the v7
        // extension-health table.
        assert_eq!(table_count, 19);
    }

    #[test]
    fn open_file_twice_preserves_data() {
        let dir = std::env::temp_dir().join(format!(
            "lighthouse-db-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("nested").join("cinema.db");

        let profile = lighthouse_core::Profile::new("Alex");
        {
            let db = Database::open(&path).unwrap();
            db.create_profile(&profile, 1_700_000_000).unwrap();
            let mode: String = db
                .connection()
                .query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .unwrap();
            assert_eq!(mode, "wal");
        }
        {
            // Second open re-runs migrations (no-op) and sees prior data.
            let db = Database::open(&path).unwrap();
            assert_eq!(db.schema_version().unwrap(), migrations::CURRENT_VERSION);
            let profiles = db.list_profiles().unwrap();
            assert_eq!(profiles.len(), 1);
            assert_eq!(profiles[0].name, "Alex");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn newer_schema_version_is_rejected() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA user_version = 999").unwrap();
        let err = migrations::migrate(&mut conn).unwrap_err();
        assert!(matches!(
            err,
            DbError::UnsupportedSchemaVersion {
                found: 999,
                supported: migrations::CURRENT_VERSION
            }
        ));
    }

    fn temp_db_path(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "lighthouse-db-lib-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cinema.db");
        (dir, path)
    }

    #[test]
    fn open_records_health_issue_for_damaged_db_but_still_opens() {
        // DB-5: damage is announced at open (health_issue + log),
        // not discovered per-feature — but open must not refuse,
        // or restore_from recovery (DB-4) would be unreachable.
        let (dir, path) = temp_db_path("health");
        {
            let mut db = Database::open(&path).unwrap();
            assert_eq!(db.health_issue(), None, "healthy db reports no issue");
            let profile = lighthouse_core::Profile::new("Alex");
            db.create_profile(&profile, 1).unwrap();
            db.connection_mut()
                .execute_batch(
                    "INSERT INTO media_items VALUES \
                     ('imdb','tt1','movie','M',2000,'[]',NULL,NULL,NULL,NULL,1,1); \
                     PRAGMA foreign_keys = OFF; \
                     INSERT INTO favorites VALUES ('no-such-profile','imdb','tt1',1)",
                )
                .unwrap();
        }
        let db = Database::open(&path).expect("damaged db still opens for recovery");
        let issue = db.health_issue().expect("orphan must be announced at open");
        assert!(
            issue.contains("foreign_key_check"),
            "unexpected health issue: {issue}"
        );
        assert_eq!(db.list_profiles().unwrap().len(), 1);
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn drop_and_close_checkpoint_wal_so_db_file_copy_is_complete() {
        // DB-9: copying only the .db file after a clean shutdown
        // (drop or close) must not silently lose committed data
        // that was still only in the -wal sidecar.
        for mode in ["drop", "close", "checkpoint"] {
            let (dir, path) = temp_db_path(mode);
            let db = Database::open(&path).unwrap();
            db.create_profile(&lighthouse_core::Profile::new("Alex"), 1)
                .unwrap();
            match mode {
                "drop" => drop(db),
                "close" => db.close().unwrap(),
                _ => {
                    db.checkpoint().unwrap();
                    // Copy while the original is still open.
                    let copy = dir.join("copy.db");
                    std::fs::copy(&path, &copy).unwrap();
                    let copied = Database::open(&copy).unwrap();
                    assert_eq!(copied.list_profiles().unwrap().len(), 1, "{mode}");
                    drop(copied);
                    drop(db);
                }
            }
            if mode != "checkpoint" {
                let copy = dir.join("copy.db");
                std::fs::copy(&path, &copy).unwrap();
                let copied = Database::open(&copy).unwrap();
                assert_eq!(
                    copied.list_profiles().unwrap().len(),
                    1,
                    "{mode}: .db-only copy lost committed data"
                );
                drop(copied);
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn erased_marker_is_absent_from_db_file_bytes() {
        // PRIV-3: logical erasure must be physical. Without
        // secure_delete, freed pages keep their bytes, so a deleted
        // token/title stays recoverable with `strings` after a
        // "successful" erasure.
        let (dir, path) = temp_db_path("secure-delete");
        let marker = "PRIV3-ERASED-MARKER-9f27c1".repeat(300);
        // Overflow pages interrupt the full value, so search for a
        // contiguous slice well inside one page.
        let needle = &marker.as_bytes()[..512];
        let db = Database::open(&path).unwrap();
        db.connection()
            .execute(
                "INSERT INTO app_settings (key, value_json, updated_at) \
                 VALUES ('priv3', ?1, 1)",
                [&marker],
            )
            .unwrap();
        // Force the marker into the main file, not just the WAL.
        db.checkpoint().unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(
            before.windows(needle.len()).any(|window| window == needle),
            "seeded marker must be in the db file before erasure"
        );

        db.connection()
            .execute("DELETE FROM app_settings WHERE key = 'priv3'", [])
            .unwrap();
        db.close().unwrap();

        let after = std::fs::read(&path).unwrap();
        assert!(
            !after.windows(needle.len()).any(|window| window == needle),
            "erased marker still recoverable from db file bytes"
        );
        let wal = path.with_extension("db-wal");
        if let Ok(wal_bytes) = std::fs::read(&wal) {
            assert!(
                !wal_bytes
                    .windows(needle.len())
                    .any(|window| window == needle),
                "erased marker still recoverable from wal bytes"
            );
        }

        // secure_delete is per-connection (not stored in the file),
        // so every open must re-apply it.
        let db = Database::open(&path).unwrap();
        let secure_delete: i64 = db
            .connection()
            .query_row("PRAGMA secure_delete", [], |row| row.get(0))
            .unwrap();
        assert_eq!(secure_delete, 1, "secure_delete must be ON at open");
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn count(db: &Database, sql: &str) -> i64 {
        db.connection()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn erasure_executor_deletes_residue_and_marker_is_absent_after_vacuum() {
        // PRIV-1/PRIV-2: the executor must actually run the core
        // intent — tokens, history/progress/dismissals/subtitle-sync,
        // and regenerable cache rows — then VACUUM so the marker is
        // absent from the file bytes, not just logically deleted.
        // Library/favorites/other profiles survive; snapshot files
        // are inventoried in the report, never silently kept or
        // silently deleted.
        use lighthouse_core::{
            ErasureIntent, ErasureTarget, MediaId, MediaItem, MediaKind, Profile,
        };

        let (dir, path) = temp_db_path("erasure");
        let marker = "PRIV1-ERASURE-MARKER-7b31d9".repeat(300);
        let needle = &marker.as_bytes()[..512];
        let db = Database::open(&path).unwrap();
        let alice = Profile::new("Alice");
        let bob = Profile::new("Bob");
        db.create_profile(&alice, 1).unwrap();
        db.create_profile(&bob, 1).unwrap();
        let item = MediaItem::new(
            MediaId::imdb("tt0000001").unwrap(),
            MediaKind::Movie,
            "Kept Library Title",
        );
        db.upsert_media_item(&item, 1).unwrap();
        db.add_favorite(alice.id, &item.id, 1).unwrap();
        for profile in [&alice, &bob] {
            db.connection()
                .execute_batch(&format!(
                    "INSERT INTO watch_history \
                         (profile_id, provider, external_id, watched_at) \
                         VALUES ('{}', 'imdb', 'tt0000001', 2); \
                     INSERT INTO playback_progress \
                         (profile_id, provider, external_id, episode_key, \
                          position_secs, duration_secs, updated_at) \
                         VALUES ('{}', 'imdb', 'tt0000001', '', 10, 100, 2); \
                     INSERT INTO continue_watching_dismissals \
                         (profile_id, provider, external_id, episode_key, \
                          position_secs, dismissed_at) \
                         VALUES ('{}', 'imdb', 'tt0000001', '', 10, 2); \
                     INSERT INTO subtitle_sync_prefs \
                         (profile_id, provider, external_id, episode_key, \
                          source_fingerprint, subtitle_track_key, language, \
                          delay_ms, rate_micro, updated_at) \
                         VALUES ('{}', 'imdb', 'tt0000001', '', 'fp', 'track', \
                                 'en', 100, 1000000, 2);",
                    profile.id, profile.id, profile.id, profile.id
                ))
                .unwrap();
        }
        db.connection()
            .execute_batch(&format!(
                "INSERT INTO installed_extensions \
                     (id, name, version, manifest_url, transport_url, \
                      manifest_json, enabled, installed_at, updated_at) \
                     VALUES ('org.example.addon', 'Example', '1', \
                             'https://x.example/{marker}/manifest.json', \
                             'https://x.example/{marker}', \
                             '{{\"token\":\"{marker}\"}}', 1, 1, 1); \
                 INSERT INTO extension_settings \
                     (extension_id, key, value_json, updated_at) \
                     VALUES ('org.example.addon', 'token', '\"{marker}\"', 1);"
            ))
            .unwrap();
        db.put_cached_metadata(
            "catalog:v2|search",
            &serde_json::json!({ "payload": marker }),
            1,
            9_999_999_999,
        )
        .unwrap();
        // Snapshot inventory fixtures: ours (incl. sidecar) listed,
        // a foreign .bak never claimed.
        let snapshot = dir.join("cinema.db.pre-restore-100-1.bak");
        std::fs::write(&snapshot, b"snapshot").unwrap();
        let snapshot_wal = dir.join("cinema.db.pre-restore-100-1.bak-wal");
        std::fs::write(&snapshot_wal, b"wal").unwrap();
        let migration_snapshot = dir.join("cinema.db.pre-v4-to-v5-100.bak");
        std::fs::write(&migration_snapshot, b"old").unwrap();
        std::fs::write(dir.join("someone-elses.bak"), b"foreign").unwrap();
        std::fs::write(dir.join("cinema.db.pre-restore-notes.txt"), b"foreign").unwrap();

        db.checkpoint().unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(
            before.windows(needle.len()).any(|window| window == needle),
            "seeded marker must be in the db file before erasure"
        );

        let report = db.execute_erasure(&ErasureIntent::everything(), Some(alice.id), 42);

        // Steps run in the core plan order, each reported.
        let targets: Vec<_> = report.steps.iter().map(|step| step.target).collect();
        assert_eq!(targets, ErasureIntent::everything().plan());
        let step = |target: ErasureTarget| {
            report
                .steps
                .iter()
                .find(|step| step.target == target)
                .unwrap()
        };
        assert_eq!(
            step(ErasureTarget::AddonTokens).outcome,
            ErasureStepOutcome::Completed
        );
        assert_eq!(step(ErasureTarget::AddonTokens).extensions_unconfigured, 1);
        assert_eq!(
            step(ErasureTarget::WatchHistory).outcome,
            ErasureStepOutcome::Completed
        );
        assert_eq!(step(ErasureTarget::WatchHistory).rows_deleted, 4);
        // DB portion done; in-memory recents / artwork files are
        // the app's to clear and must be flagged, not claimed.
        assert_eq!(
            step(ErasureTarget::SearchHistory).outcome,
            ErasureStepOutcome::AppActionRequired
        );
        assert_eq!(
            step(ErasureTarget::ImageCache).outcome,
            ErasureStepOutcome::AppActionRequired
        );
        assert_eq!(report.vacuum, ErasureVacuumOutcome::Completed);
        assert!(
            !report.is_complete(),
            "snapshots + app actions remain: {report:?}"
        );
        let inventoried: Vec<_> = report
            .snapshots_remaining
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        assert_eq!(
            inventoried,
            vec![snapshot.clone(), snapshot_wal, migration_snapshot],
            "only this database's snapshots, sorted"
        );
        assert!(report.snapshot_inventory_error.is_none());
        assert!(snapshot.exists(), "inventory must not delete snapshots");

        // Residue matrix: Alice's personal rows and all cache/token
        // rows gone; Bob, library, favorites, install record kept.
        assert_eq!(count(&db, "SELECT COUNT(*) FROM watch_history"), 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM playback_progress"), 1);
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM continue_watching_dismissals"),
            1
        );
        assert_eq!(count(&db, "SELECT COUNT(*) FROM subtitle_sync_prefs"), 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM cached_metadata"), 0);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM extension_settings"), 0);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM favorites"), 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM media_items"), 1);
        let (manifest_url, transport_url, manifest_json, enabled, updated_at): (
            Option<String>,
            Option<String>,
            Option<String>,
            i64,
            i64,
        ) = db
            .connection()
            .query_row(
                "SELECT manifest_url, transport_url, manifest_json, \
                        enabled, updated_at FROM installed_extensions",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            (
                manifest_url,
                transport_url,
                manifest_json,
                enabled,
                updated_at
            ),
            (None, None, None, 0, 42),
            "extension kept installed but unconfigured and disabled"
        );

        // Marker physically absent from db + wal while still open
        // (secure_delete + VACUUM + checkpoint), pragma still on.
        for file in [&path, &path.with_extension("db-wal")] {
            if let Ok(bytes) = std::fs::read(file) {
                assert!(
                    !bytes.windows(needle.len()).any(|window| window == needle),
                    "erased marker still recoverable from {file:?}"
                );
            }
        }
        assert_eq!(
            count(&db, "PRAGMA secure_delete"),
            1,
            "VACUUM must not drop secure_delete"
        );
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn erasure_empty_intent_is_noop_and_failed_step_does_not_skip_rest() {
        use lighthouse_core::{ErasureIntent, ErasureTarget};

        let db = Database::open_in_memory().unwrap();
        db.put_cached_metadata("k", &serde_json::json!(1), 1, 9_999_999_999)
            .unwrap();
        let report = db.execute_erasure(&ErasureIntent::none(), None, 1);
        assert!(report.steps.is_empty());
        assert_eq!(report.vacuum, ErasureVacuumOutcome::NotRunEmptyIntent);
        assert!(report.snapshots_remaining.is_empty());
        assert_eq!(count(&db, "SELECT COUNT(*) FROM cached_metadata"), 1);

        // A failing step is reported and later steps still run.
        // (Seed a history row: a BEFORE DELETE trigger only fires
        // per row actually deleted.)
        let profile = lighthouse_core::Profile::new("Alice");
        db.create_profile(&profile, 1).unwrap();
        db.connection()
            .execute_batch(&format!(
                "INSERT INTO media_items VALUES \
                     ('imdb', 'tt0000001', 'movie', 'M', 2000, '[]', \
                      NULL, NULL, NULL, NULL, 1, 1); \
                 INSERT INTO watch_history \
                     (profile_id, provider, external_id, watched_at) \
                     VALUES ('{}', 'imdb', 'tt0000001', 2)",
                profile.id
            ))
            .unwrap();
        db.connection()
            .execute_batch(
                "CREATE TRIGGER fail_history_delete \
                 BEFORE DELETE ON watch_history \
                 BEGIN SELECT RAISE(ABORT, 'nope'); END",
            )
            .unwrap();
        let intent = ErasureIntent::from_targets([
            ErasureTarget::WatchHistory,
            ErasureTarget::CachedMetadata,
        ]);
        let report = db.execute_erasure(&intent, None, 2);
        assert_eq!(report.steps[0].outcome, ErasureStepOutcome::Failed);
        assert!(report.steps[0].error.is_some());
        assert_eq!(report.steps[1].outcome, ErasureStepOutcome::Completed);
        assert_eq!(report.steps[1].rows_deleted, 1);
        assert_eq!(report.vacuum, ErasureVacuumOutcome::Completed);
        assert!(!report.is_complete());
        assert_eq!(count(&db, "SELECT COUNT(*) FROM watch_history"), 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM cached_metadata"), 0);
    }
}
