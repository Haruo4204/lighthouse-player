//! Backup / restore / integrity verification.
//!
//! - [`Database::backup_to`] uses the SQLite online-backup API
//!   (consistent under WAL, no checkpoint dance), writes to a
//!   temporary sibling, verifies it, and only then replaces the
//!   destination — a failed backup never clobbers an earlier one.
//! - [`Database::restore_from`] validates the source *before*
//!   touching the live database (integrity, foreign keys, schema
//!   version, exact schema fingerprint — no stub tables, no
//!   planted triggers/views), snapshots the current database
//!   first, and rolls back to that snapshot if anything after
//!   validation fails. The pre-restore snapshot is kept on success
//!   too, so a restore can itself be undone.
//! - Damage in the *live* database never blocks recovery (DB-4):
//!   the pre-restore snapshot is best-effort and unverified — if it
//!   cannot be verified it is kept, renamed `*.unverified.bak`,
//!   and the validated source is still restored; if it cannot even
//!   be copied, the restore still proceeds (with a warning) rather
//!   than leaving the user trapped with the damaged database.
//!   [`Database::backup_to_unverified`] is the matching forensic
//!   copy for a damaged database that [`Database::backup_to`]
//!   rightly refuses to certify.
//! - Startup recovery when there is no open handle at all
//!   (SU-1/SU-2): [`Database::probe_database_file`] classifies the
//!   file for the app banner without migrating or creating it,
//!   [`Database::quarantine_corrupt_database`] isolates a corrupt
//!   file *and its sidecars* so a fresh database can start without
//!   ever pairing with a stale `-wal`, and
//!   [`Database::restore_database_file`] installs a validated
//!   backup over an unopenable destination atomically, keeping
//!   the damaged original as a pre-restore snapshot.
//! - Pre-restore snapshots are retention-bounded
//!   ([`Database::MAX_PRE_RESTORE_SNAPSHOTS`], pruned after every
//!   restore, always keeping the snapshot just taken and the
//!   restore source) so repeated recovery cannot fill the disk
//!   with full-size copies. Quarantined originals are never
//!   pruned automatically — they are the user's only copy of the
//!   damaged library — only via the explicit
//!   [`Database::prune_quarantined_databases`].

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};

use crate::migrations::{self, CURRENT_VERSION};
use crate::models::RestoreReport;
use crate::{Database, DbError, Result};

static NAME_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_suffix() -> String {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    format!(
        "{stamp}-{}-{}",
        std::process::id(),
        NAME_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// Reserves a fresh empty file (the backup API would happily
/// overwrite an existing database; a snapshot must never clobber
/// an earlier one). An empty file is a valid empty SQLite database
/// to back up into.
fn reserve_file(path: &Path) -> Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    Ok(())
}

/// `path` with a sidecar suffix appended (`db` + `-wal`).
fn path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", path.display()))
}

/// Cheap open-time health check (DB-5): `PRAGMA quick_check(1)`
/// (first structural problem only) + `foreign_key_check`.
/// Returns a human-readable issue, or `None` when healthy. This
/// is deliberately *not* [`verify_connection`]: no exact-schema
/// or stored-type scan, so it stays affordable on every open —
/// but it catches the two damage forms that otherwise surface as
/// scattered per-feature errors (page corruption, FK orphans).
pub(crate) fn quick_health_issue(conn: &Connection) -> Option<String> {
    let quick: std::result::Result<Vec<String>, rusqlite::Error> = (|| {
        let mut stmt = conn.prepare("PRAGMA quick_check(1)")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect()
    })();
    match quick {
        Ok(rows) if rows == ["ok"] => {}
        Ok(rows) => {
            return Some(format!("quick_check failed: {}", rows.join("; ")));
        }
        Err(err) => return Some(format!("quick_check failed: {err}")),
    }
    match conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
        row.get::<_, i64>(0)
    }) {
        Ok(0) => None,
        Ok(violations) => Some(format!(
            "foreign_key_check failed: {violations} violation(s)"
        )),
        Err(err) => Some(format!("foreign_key_check failed: {err}")),
    }
}

/// Runs `PRAGMA integrity_check` + `foreign_key_check` and the
/// exact schema-fingerprint check for `version` against any
/// connection. Returns the schema version found.
pub(crate) fn verify_connection(conn: &Connection) -> Result<i64> {
    let version = migrations::schema_version(conn)?;
    if version > CURRENT_VERSION {
        return Err(DbError::UnsupportedSchemaVersion {
            found: version,
            supported: CURRENT_VERSION,
        });
    }
    if version < 1 {
        return Err(DbError::InvalidData(format!(
            "not a Lighthouse database (schema version {version})"
        )));
    }
    let integrity: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA integrity_check")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    if integrity != ["ok"] {
        return Err(DbError::InvalidData(format!(
            "integrity_check failed: {}",
            integrity.join("; ")
        )));
    }
    let fk_violations: i64 =
        conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })?;
    if fk_violations > 0 {
        return Err(DbError::InvalidData(format!(
            "foreign_key_check failed: {fk_violations} violation(s)"
        )));
    }
    migrations::verify_schema(conn, version)?;
    // DB-8: structural checks cannot see wrong-typed stored
    // values in non-STRICT tables; verify must.
    migrations::verify_column_types(conn, version)?;
    Ok(version)
}

/// Replaces `dest` with `tmp` (same directory), keeping the old
/// `dest` until the new file is in place. `rename` does not
/// replace an existing file on Windows, so an existing `dest` is
/// first moved aside and only deleted once the swap succeeded;
/// on failure it is moved back.
fn replace_file(tmp: &Path, dest: &Path) -> Result<()> {
    if !dest.exists() {
        std::fs::rename(tmp, dest)?;
        return Ok(());
    }
    let aside = dest.with_extension(format!("replaced-{}", unique_suffix()));
    std::fs::rename(dest, &aside)?;
    match std::fs::rename(tmp, dest) {
        Ok(()) => {
            let _ = std::fs::remove_file(&aside);
            Ok(())
        }
        Err(err) => {
            // Best effort: put the original back.
            let _ = std::fs::rename(&aside, dest);
            Err(err.into())
        }
    }
}

/// SQLite sidecar suffixes that must always travel with (or be
/// isolated from) their main database file. A fresh database must
/// never be created where a stale `-wal` from a previous file
/// still sits: SQLite would replay it against the new file.
const SIDECAR_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

fn parent_dir(path: &Path) -> PathBuf {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
}

fn file_name_string(path: &Path) -> Option<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

/// Flushes a staged file to storage before it is renamed into
/// place, so a power loss cannot leave a torn/zero-length file
/// where a verified backup was reported.
fn sync_file(path: &Path) -> Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .sync_all()?;
    Ok(())
}

/// Best-effort flush of the directory entry after a rename.
/// Unix only: Windows has no directory-fsync equivalent through
/// std, and the rename itself is still atomic there.
fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    {
        if let Ok(dir) = std::fs::File::open(parent_dir(path)) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Installs a staged sibling file `tmp` at `dest` without ever
/// pairing the new file with the previous file's sidecars:
/// stale `dest` sidecars are moved aside *first*, then `tmp`
/// replaces `dest`, then a staged `tmp-wal` (raw-copy backups)
/// is moved alongside. Every crash window therefore leaves
/// either the old file intact (sidecars recoverable under their
/// `.replaced-*` names) or the new file with no foreign sidecar
/// — never a new file with a stale `-wal` to replay.
fn install_staged_file(tmp: &Path, dest: &Path) -> Result<()> {
    let mut asides: Vec<(PathBuf, PathBuf)> = Vec::new();
    for suffix in SIDECAR_SUFFIXES {
        let sidecar = path_with_suffix(dest, suffix);
        if sidecar.symlink_metadata().is_ok() {
            let aside = path_with_suffix(dest, &format!("{suffix}.replaced-{}", unique_suffix()));
            if let Err(err) = std::fs::rename(&sidecar, &aside) {
                for (moved, original) in asides.iter().rev() {
                    let _ = std::fs::rename(moved, original);
                }
                return Err(err.into());
            }
            asides.push((aside, sidecar));
        }
    }
    if let Err(err) = replace_file(tmp, dest) {
        for (moved, original) in asides.iter().rev() {
            let _ = std::fs::rename(moved, original);
        }
        return Err(err);
    }
    // The new file is in place; the previous file's sidecars are
    // superseded whatever happens next.
    for (aside, _) in &asides {
        let _ = std::fs::remove_file(aside);
    }
    let tmp_wal = path_with_suffix(tmp, "-wal");
    if tmp_wal.exists() {
        std::fs::rename(&tmp_wal, path_with_suffix(dest, "-wal")).map_err(|err| {
            DbError::InvalidData(format!(
                "installed {} but its -wal sidecar could not be moved \
                 alongside it ({err}); sidecar kept at {}",
                dest.display(),
                tmp_wal.display()
            ))
        })?;
    }
    let _ = std::fs::remove_file(path_with_suffix(tmp, "-shm"));
    let _ = std::fs::remove_file(path_with_suffix(tmp, "-journal"));
    sync_parent_dir(dest);
    Ok(())
}

/// Classification of a database file for the startup banner
/// (SU-1/SU-2). See [`Database::probe_database_file`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseHealthStatus {
    /// No file (and no orphaned sidecars): a genuine first run.
    Missing,
    /// Zero-byte file, or a valid SQLite file with no schema.
    /// The report's action distinguishes a suspicious zero-byte
    /// remnant (quarantine, SU-5) from a blank SQLite file that
    /// can simply be started over.
    Empty,
    /// Opens, schema exact, quick health check passes. An older
    /// schema is healthy here: opening migrates it.
    Healthy,
    /// Damage (page corruption / FK orphans) in a database that
    /// still opens, so [`Database::restore_from`] is reachable.
    Damaged,
    /// Not a database / malformed: [`Database::open`] refuses.
    Corrupt,
    /// A readable SQLite file that is not a Lighthouse
    /// database (foreign or planted schema).
    Unrecognized,
    /// Written by a newer build. Never quarantine this: the fix
    /// is updating the app, not stranding the newer library.
    NewerSchema,
    /// Locked/busy (another process): retry, do not touch files.
    Busy,
    /// Cannot be opened for a non-corruption reason (directory,
    /// permissions, I/O): manual intervention, do not touch files.
    Unopenable,
    /// Main file missing but `-wal`/`-shm`/`-journal` remain:
    /// committed data may live only in the sidecars (SU-5).
    OrphanedSidecars,
}

/// What the app banner should offer for a health report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseRecoveryAction {
    /// Healthy: no banner.
    None,
    /// Missing/blank: start fresh, no banner needed.
    StartFresh,
    /// Offer restoring a backup (in-app `restore_from` when the
    /// database opened damaged, `restore_database_file` when not).
    RestoreBackup,
    /// Offer isolating the damaged file and starting fresh
    /// (preserving it), or restoring a backup over it.
    QuarantineAndStartFresh,
    /// Newer schema: tell the user to update the app.
    UpdateApp,
    /// Transient (locked): offer Retry, which must re-attempt open.
    Retry,
    /// Directory/permissions/I/O: show the path, offer opening
    /// the data folder; no file surgery from the banner.
    ManualIntervention,
}

/// Health of a database file (or open database), shaped for the
/// startup banner: status, human-readable issue, and the one
/// recovery action to offer. Produced by
/// [`Database::probe_database_file`] (no handle needed),
/// [`Database::health_report`] and
/// [`Database::refresh_health_report`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseHealthReport {
    /// File probed, or the open database's path (`None` in-memory).
    pub path: Option<PathBuf>,
    /// Classification; see [`DatabaseHealthStatus`].
    pub status: DatabaseHealthStatus,
    /// Human-readable problem detail for the banner, if any.
    /// Raw SQLite wording: show it as detail, not as the headline.
    pub issue: Option<String>,
    /// Schema version found, when it could be read.
    pub schema_version: Option<i64>,
    /// Recovery action the banner should offer.
    pub recovery_action: DatabaseRecoveryAction,
}

impl DatabaseHealthReport {
    fn new(
        path: Option<PathBuf>,
        status: DatabaseHealthStatus,
        issue: Option<String>,
        schema_version: Option<i64>,
        recovery_action: DatabaseRecoveryAction,
    ) -> Self {
        Self {
            path,
            status,
            issue,
            schema_version,
            recovery_action,
        }
    }

    /// True only for [`DatabaseHealthStatus::Healthy`].
    pub fn is_healthy(&self) -> bool {
        self.status == DatabaseHealthStatus::Healthy
    }

    /// True when the file is damaged/corrupt/foreign/orphaned
    /// (as opposed to missing, empty, locked, or newer).
    pub fn is_damaged(&self) -> bool {
        matches!(
            self.status,
            DatabaseHealthStatus::Damaged
                | DatabaseHealthStatus::Corrupt
                | DatabaseHealthStatus::Unrecognized
                | DatabaseHealthStatus::OrphanedSidecars
        )
    }

    /// Whether the banner must be shown at all: everything except
    /// healthy and a genuine fresh start.
    pub fn needs_banner(&self) -> bool {
        !matches!(
            self.recovery_action,
            DatabaseRecoveryAction::None | DatabaseRecoveryAction::StartFresh
        )
    }

    /// Whether [`Database::quarantine_corrupt_database`] will
    /// accept this file. Deliberately false for healthy, newer,
    /// locked, unopenable, and damaged-but-openable databases.
    pub fn can_quarantine(&self) -> bool {
        self.recovery_action == DatabaseRecoveryAction::QuarantineAndStartFresh
    }

    /// Whether restoring a validated backup over this file is a
    /// sound offer (`restore_from` if it opened damaged,
    /// `restore_database_file` otherwise).
    pub fn can_restore_backup(&self) -> bool {
        matches!(
            self.status,
            DatabaseHealthStatus::Missing
                | DatabaseHealthStatus::Empty
                | DatabaseHealthStatus::Damaged
                | DatabaseHealthStatus::Corrupt
                | DatabaseHealthStatus::Unrecognized
                | DatabaseHealthStatus::OrphanedSidecars
        )
    }
}

/// Outcome of [`Database::quarantine_corrupt_database`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuarantineReport {
    /// Path that was isolated; guaranteed absent (with sidecars)
    /// when this report is returned, so starting fresh is safe.
    pub original_path: PathBuf,
    /// Where the damaged file was preserved
    /// (`<file>.quarantine-<stamp>-<pid>-<seq>.bak`, sidecars
    /// alongside under the same base). For orphaned-sidecars-only
    /// isolation the base file itself may not exist, only its
    /// sidecars. Never pruned automatically.
    pub quarantined_path: PathBuf,
    /// Sidecar paths moved alongside `quarantined_path`.
    pub moved_sidecars: Vec<PathBuf>,
    /// Quarantined files for this database now retained in the
    /// directory, including this one. The banner can warn when
    /// repeated corruption is accumulating full-size copies;
    /// pruning is explicit via
    /// [`Database::prune_quarantined_databases`].
    pub retained_quarantines: usize,
}

/// Outcome of a snapshot-retention prune.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRetentionReport {
    /// Snapshot files kept, newest first.
    pub kept: Vec<PathBuf>,
    /// Snapshot files removed (with their sidecars), newest first.
    pub removed: Vec<PathBuf>,
}

/// Which recovery files a retention prune applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryFileKind {
    PreRestore,
    Quarantine,
}

impl RecoveryFileKind {
    fn infix(self) -> &'static str {
        match self {
            Self::PreRestore => ".pre-restore-",
            Self::Quarantine => ".quarantine-",
        }
    }

    fn matches(self, file_name: &str, db_file_name: &str) -> bool {
        let Some(rest) = file_name
            .strip_prefix(db_file_name)
            .and_then(|rest| rest.strip_prefix(self.infix()))
        else {
            return false;
        };
        // `<stamp>-<pid>-<seq>.bak` or `....unverified.bak`, with a
        // non-empty middle. Anything else is a foreign file that
        // merely resembles a snapshot and must never be deleted.
        let stem = rest
            .strip_suffix(".unverified.bak")
            .or_else(|| rest.strip_suffix(".bak"));
        stem.is_some_and(|stem| !stem.is_empty())
    }
}

/// Lists recovery files for `db_file_name` in `parent`, newest
/// first (mtime, then name). Only regular files count: symlinks
/// and directories with snapshot-like names are foreign and are
/// never counted, kept, or deleted.
fn list_recovery_files(
    parent: &Path,
    db_file_name: &str,
    kind: RecoveryFileKind,
) -> Result<Vec<PathBuf>> {
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !kind.matches(&name, db_file_name) {
            continue;
        }
        let Ok(meta) = entry.path().symlink_metadata() else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        files.push((meta.modified().unwrap_or(UNIX_EPOCH), entry.path()));
    }
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    Ok(files.into_iter().map(|(_, path)| path).collect())
}

/// Retention prune shared by the public prunes and the automatic
/// post-restore cap. `keep` is clamped to at least 1 and every
/// `protected` file is kept regardless of age (the snapshot just
/// taken, the restore source), so the bound can be exceeded by
/// protected files but the newest snapshot is never deleted.
fn prune_recovery_files(
    db_path: &Path,
    kind: RecoveryFileKind,
    keep: usize,
    protected: &[&Path],
) -> Result<SnapshotRetentionReport> {
    let file_name = file_name_string(db_path)
        .ok_or_else(|| DbError::InvalidData("database path has no file name".into()))?;
    let parent = parent_dir(db_path);
    let files = list_recovery_files(&parent, &file_name, kind)?;
    let keep = keep.max(1);
    let protected_abs: Vec<PathBuf> = protected.iter().map(|path| absolute(path)).collect();
    let mut kept = Vec::new();
    let mut removed = Vec::new();
    for path in files {
        let is_protected = protected_abs.contains(&absolute(&path));
        if is_protected || kept.len() < keep {
            kept.push(path);
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {
                for suffix in SIDECAR_SUFFIXES {
                    let _ = std::fs::remove_file(path_with_suffix(&path, suffix));
                }
                removed.push(path);
            }
            Err(err) => {
                // Locked/open elsewhere: keep it for the next prune
                // rather than failing the restore that triggered us.
                tracing::warn!(
                    snapshot = %path.display(),
                    error = %err,
                    "could not prune old recovery snapshot; keeping it"
                );
                kept.push(path);
            }
        }
    }
    if !removed.is_empty() {
        sync_parent_dir(db_path);
    }
    Ok(SnapshotRetentionReport { kept, removed })
}

/// Best-effort automatic retention after a restore. Failure to
/// prune never fails the restore itself.
fn prune_pre_restore_best_effort(db_path: &Path, protected: &[&Path]) {
    match prune_recovery_files(
        db_path,
        RecoveryFileKind::PreRestore,
        Database::MAX_PRE_RESTORE_SNAPSHOTS,
        protected,
    ) {
        Ok(report) if !report.removed.is_empty() => {
            tracing::info!(
                removed = report.removed.len(),
                kept = report.kept.len(),
                "pruned old pre-restore snapshots (retention cap)"
            );
        }
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(error = %err, "pre-restore snapshot retention prune failed");
        }
    }
}

/// Maps a SQLite failure to a health classification. Unknown
/// failures are `Unopenable` (manual/retry), never `Corrupt`:
/// quarantine must only be offered on positive evidence of
/// corruption, not on an I/O error that renaming would hide.
fn classify_sqlite_error(err: &rusqlite::Error) -> DatabaseHealthStatus {
    use rusqlite::ErrorCode;
    match err {
        rusqlite::Error::SqliteFailure(failure, _) => match failure.code {
            ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => DatabaseHealthStatus::Corrupt,
            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => DatabaseHealthStatus::Busy,
            _ => DatabaseHealthStatus::Unopenable,
        },
        _ => DatabaseHealthStatus::Unopenable,
    }
}

/// Opens an existing database file for reading/validation
/// without endangering its sidecars. A read-write open+close of
/// a corrupt file makes SQLite delete its `-wal`/`-shm` on
/// close — destroying exactly the evidence quarantine and
/// snapshots exist to preserve — so this opens read-only first
/// (which can still read an un-checkpointed WAL when the `-shm`
/// index exists or can be created) and only falls back to
/// read-write, without CREATE, when read-only cannot perform
/// WAL recovery (`CannotOpen`/`ReadOnly`). A missing file errors
/// and is never created.
fn open_existing(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    match migrations::schema_version(&conn) {
        Ok(_) => Ok(conn),
        Err(DbError::Sqlite(rusqlite::Error::SqliteFailure(failure, _)))
            if matches!(
                failure.code,
                rusqlite::ErrorCode::CannotOpen | rusqlite::ErrorCode::ReadOnly
            ) =>
        {
            drop(conn);
            Ok(Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE,
            )?)
        }
        Err(err) => Err(err),
    }
}

fn action_for_status(status: DatabaseHealthStatus) -> DatabaseRecoveryAction {
    match status {
        DatabaseHealthStatus::Missing => DatabaseRecoveryAction::StartFresh,
        DatabaseHealthStatus::Empty => DatabaseRecoveryAction::StartFresh,
        DatabaseHealthStatus::Healthy => DatabaseRecoveryAction::None,
        DatabaseHealthStatus::Damaged => DatabaseRecoveryAction::RestoreBackup,
        DatabaseHealthStatus::Corrupt
        | DatabaseHealthStatus::Unrecognized
        | DatabaseHealthStatus::OrphanedSidecars => DatabaseRecoveryAction::QuarantineAndStartFresh,
        DatabaseHealthStatus::NewerSchema => DatabaseRecoveryAction::UpdateApp,
        DatabaseHealthStatus::Busy => DatabaseRecoveryAction::Retry,
        DatabaseHealthStatus::Unopenable => DatabaseRecoveryAction::ManualIntervention,
    }
}

impl Database {
    /// Pre-restore snapshots retained per database file. The
    /// newest is the undo path for the last restore; two older
    /// ones survive in case the newest was taken from an
    /// already-damaged state. Enforced automatically after every
    /// restore (keeping the just-taken snapshot and the restore
    /// source even past the cap); quarantined originals are
    /// exempt and only pruned explicitly.
    pub const MAX_PRE_RESTORE_SNAPSHOTS: usize = 3;

    /// Path of the database file, or `None` for in-memory.
    pub fn path(&self) -> Option<PathBuf> {
        match self.conn.path() {
            Some(path) if !path.is_empty() && path != ":memory:" => Some(PathBuf::from(path)),
            _ => None,
        }
    }

    /// `PRAGMA integrity_check` rows: `["ok"]` when healthy,
    /// otherwise one description per problem found. This is a
    /// full scan — call it from settings/diagnostics, not per frame.
    pub fn integrity_check(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("PRAGMA integrity_check")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Full health verification: integrity, foreign keys, exact
    /// schema, and stored-value types. `Ok(version)` when healthy.
    pub fn verify(&self) -> Result<i64> {
        verify_connection(&self.conn)
    }

    /// Banner-shaped health of this open database, from the
    /// open-time (or last refreshed) quick check. A damaged
    /// report means: show the banner and offer
    /// [`Database::restore_from`] — the database opened precisely
    /// so that recovery stays reachable (SU-1).
    pub fn health_report(&self) -> DatabaseHealthReport {
        match self.health_issue() {
            Some(issue) => DatabaseHealthReport::new(
                self.path(),
                DatabaseHealthStatus::Damaged,
                Some(issue.to_owned()),
                self.schema_version().ok(),
                DatabaseRecoveryAction::RestoreBackup,
            ),
            None => DatabaseHealthReport::new(
                self.path(),
                DatabaseHealthStatus::Healthy,
                None,
                self.schema_version().ok(),
                DatabaseRecoveryAction::None,
            ),
        }
    }

    /// Re-runs the cheap health check (quick_check +
    /// foreign_key_check) and returns the refreshed banner
    /// report. Use after an external repair attempt or when the
    /// user asks to re-check; the full check is
    /// [`Database::verify`].
    pub fn refresh_health_report(&mut self) -> DatabaseHealthReport {
        self.refresh_health_issue();
        self.health_report()
    }

    /// Classifies the database file at `path` for the startup
    /// banner, without needing (or creating) an open database —
    /// the SU-2 case where [`Database::open`] itself refused.
    ///
    /// Infallible: every failure mode is a status in the report,
    /// with the one recovery action to offer. The probe never
    /// creates a missing file, never migrates an older schema,
    /// and never writes rows; it opens read-only without CREATE
    /// (so probing a corrupt file cannot make SQLite delete its
    /// `-wal` evidence on close; see `open_existing`) and runs
    /// the same cheap quick health check as open, so call it
    /// after a failed open or for diagnostics rather than before
    /// every open (which would pay the scan twice).
    pub fn probe_database_file(path: impl AsRef<Path>) -> DatabaseHealthReport {
        let path = path.as_ref();
        let report = |status, issue, version| {
            DatabaseHealthReport::new(
                Some(path.to_path_buf()),
                status,
                issue,
                version,
                action_for_status(status),
            )
        };
        let sidecars_present: Vec<&str> = SIDECAR_SUFFIXES
            .into_iter()
            .filter(|suffix| path_with_suffix(path, suffix).symlink_metadata().is_ok())
            .collect();
        match std::fs::metadata(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if sidecars_present.is_empty() {
                    return report(DatabaseHealthStatus::Missing, None, None);
                }
                return report(
                    DatabaseHealthStatus::OrphanedSidecars,
                    Some(format!(
                        "database file is missing but sidecar(s) {} remain; \
                         committed data may exist only there",
                        sidecars_present.join(", ")
                    )),
                    None,
                );
            }
            Err(err) => {
                return report(
                    DatabaseHealthStatus::Unopenable,
                    Some(format!("cannot stat database file: {err}")),
                    None,
                );
            }
            Ok(meta) if meta.is_dir() => {
                return report(
                    DatabaseHealthStatus::Unopenable,
                    Some("database path is a directory".into()),
                    None,
                );
            }
            Ok(meta) if meta.len() == 0 => {
                // SU-5: a zero-byte remnant must not impersonate a
                // first run. Quarantine (preserving any sidecars)
                // before starting fresh over it.
                let mut issue = "database file is empty (0 bytes); a previous library \
                     could not be read"
                    .to_owned();
                if !sidecars_present.is_empty() {
                    issue.push_str(&format!(
                        "; sidecar(s) {} remain",
                        sidecars_present.join(", ")
                    ));
                }
                return DatabaseHealthReport::new(
                    Some(path.to_path_buf()),
                    DatabaseHealthStatus::Empty,
                    Some(issue),
                    None,
                    DatabaseRecoveryAction::QuarantineAndStartFresh,
                );
            }
            Ok(_) => {}
        }
        let conn = match open_existing(path) {
            Ok(conn) => conn,
            Err(DbError::Sqlite(err)) => {
                let status = classify_sqlite_error(&err);
                return report(status, Some(err.to_string()), None);
            }
            Err(err) => {
                return report(
                    DatabaseHealthStatus::Unopenable,
                    Some(err.to_string()),
                    None,
                );
            }
        };
        // Classify locks as Busy promptly instead of blocking the
        // banner behind another process.
        let _ = conn.busy_timeout(Duration::ZERO);
        let version = match migrations::schema_version(&conn) {
            Ok(version) => version,
            Err(DbError::Sqlite(err)) => {
                let status = classify_sqlite_error(&err);
                return report(status, Some(err.to_string()), None);
            }
            Err(err) => {
                return report(
                    DatabaseHealthStatus::Unopenable,
                    Some(err.to_string()),
                    None,
                );
            }
        };
        if version > CURRENT_VERSION {
            return report(
                DatabaseHealthStatus::NewerSchema,
                Some(format!(
                    "schema version {version} is newer than supported \
                     version {CURRENT_VERSION}; update the app"
                )),
                Some(version),
            );
        }
        if version < 0 {
            return report(
                DatabaseHealthStatus::Unrecognized,
                Some(format!("invalid schema version {version}")),
                Some(version),
            );
        }
        if version == 0 {
            // Blank SQLite file vs populated foreign/adoptable
            // schema. Adoption of a known shape happens in
            // migrations on open; the probe only classifies.
            let tables: std::result::Result<i64, rusqlite::Error> = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                [],
                |row| row.get(0),
            );
            return match tables {
                Ok(0) => report(DatabaseHealthStatus::Empty, None, Some(0)),
                Ok(_) => {
                    let adoptable = (1..=CURRENT_VERSION)
                        .any(|candidate| migrations::verify_schema(&conn, candidate).is_ok());
                    if adoptable {
                        match quick_health_issue(&conn) {
                            Some(issue) => {
                                report(DatabaseHealthStatus::Damaged, Some(issue), Some(0))
                            }
                            None => report(DatabaseHealthStatus::Healthy, None, Some(0)),
                        }
                    } else {
                        report(
                            DatabaseHealthStatus::Unrecognized,
                            Some(
                                "database contains tables but matches no known \
                                 Lighthouse schema"
                                    .into(),
                            ),
                            Some(0),
                        )
                    }
                }
                Err(err) => {
                    let status = classify_sqlite_error(&err);
                    report(status, Some(err.to_string()), Some(0))
                }
            };
        }
        if let Err(err) = migrations::verify_schema(&conn, version) {
            let status = match &err {
                DbError::Sqlite(sqlite_err) => classify_sqlite_error(sqlite_err),
                _ => DatabaseHealthStatus::Unrecognized,
            };
            // A fingerprint mismatch on a readable file is
            // Unrecognized; only positive SQLite corruption
            // evidence upgrades it to Corrupt.
            let status = if status == DatabaseHealthStatus::Unopenable {
                DatabaseHealthStatus::Unrecognized
            } else {
                status
            };
            return report(status, Some(err.to_string()), Some(version));
        }
        match quick_health_issue(&conn) {
            Some(issue) => report(DatabaseHealthStatus::Damaged, Some(issue), Some(version)),
            None => report(DatabaseHealthStatus::Healthy, None, Some(version)),
        }
    }

    /// Isolates a corrupt/unrecognized database file (and its
    /// `-wal`/`-shm`/`-journal` sidecars) under a quarantine name
    /// so the app can start fresh without destroying the damaged
    /// library and without a stale `-wal` pairing with the new
    /// file (SU-2). This is the banner's
    /// "quarantine and start fresh" action.
    ///
    /// Safety contract:
    /// - Only files [`Database::probe_database_file`] classifies
    ///   as quarantinable are moved. Healthy, newer-schema,
    ///   locked, unopenable, missing, and damaged-but-openable
    ///   databases are refused untouched (the last belongs to
    ///   [`Database::restore_from`]).
    /// - Sidecars move *before* the main file, so no crash or
    ///   failure window leaves an orphaned `-wal` at the original
    ///   path for a fresh database to replay. A mid-move failure
    ///   rolls the sidecars back best-effort.
    /// - On `Ok`, the original path and all its sidecars are
    ///   verified absent: only then may the caller create a
    ///   fresh database there. If something reappeared (another
    ///   process is writing), this errors and names it instead.
    /// - The caller must hold no open handle on the file and
    ///   should be the single app instance; renaming a file
    ///   another process has open is refused by Windows and
    ///   merely confusing elsewhere.
    ///
    /// Quarantined files are never pruned automatically.
    pub fn quarantine_corrupt_database(path: impl AsRef<Path>) -> Result<QuarantineReport> {
        let path = path.as_ref();
        let health = Self::probe_database_file(path);
        if !health.can_quarantine() {
            return Err(DbError::InvalidData(format!(
                "refusing to quarantine {}: status is {:?} ({})",
                path.display(),
                health.status,
                health.issue.as_deref().unwrap_or("no issue reported")
            )));
        }
        let file_name = file_name_string(path)
            .ok_or_else(|| DbError::InvalidData("database path has no file name".into()))?;
        let parent = parent_dir(path);
        // Fresh quarantine base that collides with nothing,
        // including its own sidecar names.
        let base = loop {
            let candidate = parent.join(format!("{file_name}.quarantine-{}.bak", unique_suffix()));
            let taken = candidate.symlink_metadata().is_ok()
                || SIDECAR_SUFFIXES.iter().any(|suffix| {
                    path_with_suffix(&candidate, suffix)
                        .symlink_metadata()
                        .is_ok()
                });
            if !taken {
                break candidate;
            }
        };
        let mut moved_sidecars: Vec<PathBuf> = Vec::new();
        let rollback = |moved: &[PathBuf]| {
            for sidecar in moved.iter().rev() {
                if let Some(suffix) = SIDECAR_SUFFIXES
                    .iter()
                    .find(|suffix| sidecar.as_os_str().to_string_lossy().ends_with(**suffix))
                {
                    let _ = std::fs::rename(sidecar, path_with_suffix(path, suffix));
                }
            }
        };
        for suffix in SIDECAR_SUFFIXES {
            let sidecar = path_with_suffix(path, suffix);
            if sidecar.symlink_metadata().is_ok() {
                let dest = path_with_suffix(&base, suffix);
                if let Err(err) = std::fs::rename(&sidecar, &dest) {
                    rollback(&moved_sidecars);
                    return Err(err.into());
                }
                moved_sidecars.push(dest);
            }
        }
        if path.symlink_metadata().is_ok() {
            if let Err(err) = std::fs::rename(path, &base) {
                rollback(&moved_sidecars);
                return Err(err.into());
            }
        }
        // Fresh start is only safe once nothing remains to pair
        // with the new file.
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let remaining = path_with_suffix(path, suffix);
            if remaining.symlink_metadata().is_ok() {
                return Err(DbError::InvalidData(format!(
                    "quarantined database to {} but {} reappeared at the \
                     original path (another process may be writing); \
                     do not start fresh until it is resolved",
                    base.display(),
                    remaining.display()
                )));
            }
        }
        sync_parent_dir(path);
        let retained_quarantines =
            list_recovery_files(&parent, &file_name, RecoveryFileKind::Quarantine)
                .map(|files| files.len())
                .unwrap_or(1);
        tracing::warn!(
            original = %path.display(),
            quarantined = %base.display(),
            "quarantined corrupt database; starting fresh is now safe"
        );
        Ok(QuarantineReport {
            original_path: path.to_path_buf(),
            quarantined_path: base,
            moved_sidecars,
            retained_quarantines,
        })
    }

    /// Installs a validated backup over the database file at
    /// `dest` without needing an open handle — the SU-2
    /// "restore from backup" action when `dest` itself will not
    /// open (garbage, truncated, foreign schema). For a database
    /// that opens damaged, prefer [`Database::restore_from`].
    ///
    /// Atomicity order: (1) `src` is fully validated before
    /// anything is touched, so a corrupt/newer/foreign backup
    /// changes nothing; (2) the backup is staged into a verified,
    /// fsynced sibling temp file; (3) any existing `dest` is
    /// preserved byte-for-byte (main file + `-wal`) as a
    /// pre-restore snapshot, labelled `*.unverified.bak` when it
    /// does not verify; (4) the staged file is installed with
    /// stale-sidecar isolation (see `install_staged_file`);
    /// (5) the installed file is opened, migrated if older, and
    /// verified — on failure the snapshot is copied back and the
    /// original error returned, snapshot kept either way.
    /// Retention pruning then bounds pre-restore snapshots,
    /// protecting the snapshot just taken and `src` itself.
    ///
    /// Refuses when `dest` is missing but orphaned sidecars
    /// remain (quarantine them first, so they are preserved
    /// rather than paired with the restored file), when `src`
    /// is `dest` or one of its sidecars, and when `dest` is a
    /// directory. The caller must hold no open handle on `dest`.
    pub fn restore_database_file(
        src: impl AsRef<Path>,
        dest: impl AsRef<Path>,
    ) -> Result<RestoreReport> {
        let src = src.as_ref();
        let dest = dest.as_ref();
        if dest.is_dir() {
            return Err(DbError::InvalidData(
                "restore destination is a directory".into(),
            ));
        }
        for suffix in ["", "-wal", "-shm", "-journal"] {
            if absolute(src) == absolute(&path_with_suffix(dest, suffix))
                || absolute(dest) == absolute(&path_with_suffix(src, suffix))
            {
                return Err(DbError::InvalidData(
                    "restore source and destination overlap (same file or sidecar)".into(),
                ));
            }
        }
        if dest.symlink_metadata().is_err()
            && SIDECAR_SUFFIXES
                .iter()
                .any(|suffix| path_with_suffix(dest, suffix).symlink_metadata().is_ok())
        {
            return Err(DbError::InvalidData(
                "destination is missing but orphaned sidecars remain; \
                 quarantine them before restoring"
                    .into(),
            ));
        }
        // (1) Validate the source before touching anything.
        let restored_schema_version = {
            let source = open_existing(src)?;
            verify_connection(&source)?
        };
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file_name = file_name_string(dest)
            .ok_or_else(|| DbError::InvalidData("restore destination has no file name".into()))?;
        let parent = parent_dir(dest);

        // (2) Stage a verified copy next to the destination.
        let tmp = loop {
            let candidate = parent.join(format!(".{file_name}.tmp-{}", unique_suffix()));
            match reserve_file(&candidate) {
                Ok(()) => break candidate,
                Err(DbError::Io(err)) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        };
        let staged = (|| -> Result<()> {
            {
                let source = open_existing(src)?;
                let mut dst = Connection::open(&tmp)?;
                let backup = rusqlite::backup::Backup::new(&source, &mut dst)?;
                backup.run_to_completion(128, Duration::from_millis(10), None)?;
                drop(backup);
                dst.pragma_update(None, "journal_mode", "DELETE")?;
            }
            let check = Connection::open_with_flags(&tmp, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            verify_connection(&check)?;
            drop(check);
            sync_file(&tmp)
        })();
        if let Err(err) = staged {
            let _ = std::fs::remove_file(&tmp);
            for suffix in SIDECAR_SUFFIXES {
                let _ = std::fs::remove_file(path_with_suffix(&tmp, suffix));
            }
            return Err(err);
        }

        // (3) Preserve the existing destination byte-for-byte.
        let snapshot = if dest.symlink_metadata().is_ok() {
            let reserved = loop {
                let candidate =
                    parent.join(format!("{file_name}.pre-restore-{}.bak", unique_suffix()));
                match reserve_file(&candidate) {
                    Ok(()) => break candidate,
                    Err(DbError::Io(err)) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        continue;
                    }
                    Err(err) => {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(err);
                    }
                }
            };
            let copied = (|| -> Result<()> {
                std::fs::copy(dest, &reserved)?;
                let wal = path_with_suffix(dest, "-wal");
                if wal.exists() {
                    std::fs::copy(&wal, path_with_suffix(&reserved, "-wal"))?;
                }
                sync_file(&reserved)
            })();
            if let Err(err) = copied {
                let _ = std::fs::remove_file(&tmp);
                let _ = std::fs::remove_file(&reserved);
                let _ = std::fs::remove_file(path_with_suffix(&reserved, "-wal"));
                return Err(err);
            }
            // Label snapshots that do not verify (the expected
            // case for the corrupt files this API exists for).
            let verified = open_existing(&reserved).and_then(|check| verify_connection(&check));
            match verified {
                Ok(_) => Some(reserved),
                Err(_) => {
                    let labelled = reserved.with_extension("unverified.bak");
                    match std::fs::rename(&reserved, &labelled) {
                        Ok(()) => {
                            let wal = path_with_suffix(&reserved, "-wal");
                            if wal.exists() {
                                let _ = std::fs::rename(&wal, path_with_suffix(&labelled, "-wal"));
                            }
                            Some(labelled)
                        }
                        Err(_) => Some(reserved),
                    }
                }
            }
        } else {
            None
        };

        // (4)+(5) Install, then open/migrate/verify the result.
        let attempt = install_staged_file(&tmp, dest).and_then(|()| {
            let installed = Database::open(dest)?;
            match installed.health_issue() {
                Some(issue) => Err(DbError::InvalidData(format!(
                    "restored database failed health check: {issue}"
                ))),
                None => installed.verify().map(|_| ()),
            }
        });
        let _ = std::fs::remove_file(&tmp);
        match attempt {
            Ok(()) => {
                let mut protected: Vec<&Path> = vec![src];
                if let Some(snapshot) = &snapshot {
                    protected.push(snapshot);
                }
                prune_pre_restore_best_effort(dest, &protected);
                Ok(RestoreReport {
                    pre_restore_snapshot: snapshot,
                    restored_schema_version,
                })
            }
            Err(err) => {
                let Some(snapshot) = snapshot else {
                    return Err(DbError::InvalidData(format!(
                        "restore failed ({err}) and there was no previous \
                         database to roll back to"
                    )));
                };
                // Copy the snapshot back (keeping the snapshot
                // file itself) through the same staged install.
                let rollback_tmp = parent.join(format!(".{file_name}.tmp-{}", unique_suffix()));
                let rollback = (|| -> Result<()> {
                    std::fs::copy(&snapshot, &rollback_tmp)?;
                    let wal = path_with_suffix(&snapshot, "-wal");
                    if wal.exists() {
                        std::fs::copy(&wal, path_with_suffix(&rollback_tmp, "-wal"))?;
                    }
                    sync_file(&rollback_tmp)?;
                    install_staged_file(&rollback_tmp, dest)
                })();
                let _ = std::fs::remove_file(&rollback_tmp);
                prune_pre_restore_best_effort(dest, &[src, &snapshot]);
                match rollback {
                    Ok(()) => Err(err),
                    Err(rollback_err) => Err(DbError::InvalidData(format!(
                        "restore failed ({err}) and rollback to snapshot {} \
                         also failed ({rollback_err}); snapshot kept for manual recovery",
                        snapshot.display()
                    ))),
                }
            }
        }
    }

    /// Prunes pre-restore snapshots for the database at `db_path`
    /// to the newest `keep` (clamped to at least 1: the newest
    /// snapshot is never deleted). Only files matching this
    /// database's snapshot naming are touched; foreign files,
    /// symlinks, pre-migration snapshots, and quarantined
    /// originals are left alone. Restores already enforce
    /// [`Database::MAX_PRE_RESTORE_SNAPSHOTS`] automatically;
    /// this is for settings/diagnostics and tighter caps.
    pub fn prune_pre_restore_snapshots(
        db_path: impl AsRef<Path>,
        keep: usize,
    ) -> Result<SnapshotRetentionReport> {
        prune_recovery_files(db_path.as_ref(), RecoveryFileKind::PreRestore, keep, &[])
    }

    /// Prunes quarantined databases for `db_path` to the newest
    /// `keep` (clamped to at least 1). Explicit only: quarantine
    /// files are the user's preserved damaged library and are
    /// never deleted automatically, so call this only from a
    /// user-confirmed cleanup action.
    pub fn prune_quarantined_databases(
        db_path: impl AsRef<Path>,
        keep: usize,
    ) -> Result<SnapshotRetentionReport> {
        prune_recovery_files(db_path.as_ref(), RecoveryFileKind::Quarantine, keep, &[])
    }

    /// Writes a consistent standalone backup to `dest` via the
    /// SQLite online-backup API, then verifies the written file
    /// (integrity + foreign keys + exact schema) before replacing
    /// any existing file at `dest`. On failure `dest` is left
    /// exactly as it was and no partial file remains. Parent
    /// directories are created. Refuses while a transaction is
    /// open, and refuses to overwrite the live database (or its
    /// WAL sidecars).
    ///
    /// A damaged live database fails this verification by design;
    /// use [`Database::backup_to_unverified`] for a forensic copy
    /// of one.
    pub fn backup_to(&self, dest: impl AsRef<Path>) -> Result<()> {
        self.backup_to_impl(dest.as_ref(), true)
    }

    /// Best-effort copy of the database to `dest` *without*
    /// verification, for recovering/forensically preserving a
    /// damaged database that [`Database::backup_to`] refuses
    /// (DB-4). Same destination safety rules and atomic replace
    /// as `backup_to`, but the result may itself be damaged and
    /// may not pass [`Database::verify`] or restore validation.
    /// If the online-backup API cannot even read the live file
    /// (page corruption), falls back to a raw copy of the database
    /// file plus its `-wal` sidecar (the `-shm` index is
    /// rebuildable and deliberately not copied).
    pub fn backup_to_unverified(&self, dest: impl AsRef<Path>) -> Result<()> {
        self.backup_to_impl(dest.as_ref(), false)
    }

    fn backup_to_impl(&self, dest: &Path, verify: bool) -> Result<()> {
        if self.in_transaction() {
            return Err(DbError::InvalidData(
                "cannot back up while a transaction is open".into(),
            ));
        }
        if dest.is_dir() {
            return Err(DbError::InvalidData(
                "backup destination is a directory".into(),
            ));
        }
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        if let Some(live) = self.path() {
            let dest_abs = absolute(dest);
            for suffix in ["", "-wal", "-shm", "-journal"] {
                if dest_abs == absolute(&path_with_suffix(&live, suffix)) {
                    return Err(DbError::InvalidData(
                        "backup destination is the live database file".into(),
                    ));
                }
            }
        }
        let file_name = dest
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .ok_or_else(|| DbError::InvalidData("backup destination has no file name".into()))?;
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), PathBuf::from);
        let tmp = loop {
            let candidate = parent.join(format!(".{file_name}.tmp-{}", unique_suffix()));
            match reserve_file(&candidate) {
                Ok(()) => break candidate,
                Err(DbError::Io(err)) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        };
        // Install with stale-sidecar isolation: the previous
        // dest's `-wal` is moved aside before the new file lands,
        // so no crash window pairs the new backup with a stale
        // WAL to replay against it.
        let result = self
            .backup_into(&tmp, verify)
            .and_then(|()| install_staged_file(&tmp, dest));
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
            let _ = std::fs::remove_file(path_with_suffix(&tmp, "-wal"));
            let _ = std::fs::remove_file(path_with_suffix(&tmp, "-shm"));
        }
        result
    }

    /// Backs this database up into the already-reserved empty file
    /// at `dest`. With `verify`, the written file must pass
    /// [`verify_connection`]. Without it, the copy is best-effort:
    /// online-backup first, raw file copy if even that cannot read
    /// the (damaged) live database.
    fn backup_into(&self, dest: &Path, verify: bool) -> Result<()> {
        let online = (|| -> Result<()> {
            let mut dst = Connection::open(dest)?;
            let backup = rusqlite::backup::Backup::new(&self.conn, &mut dst)?;
            backup.run_to_completion(128, Duration::from_millis(10), None)?;
            drop(backup);
            // Standalone file: leave WAL mode so the backup has no
            // -wal/-shm sidecars a user could lose when copying it.
            // On a damaged copy this pragma may fail; unverified
            // copies keep the file anyway.
            match dst.pragma_update(None, "journal_mode", "DELETE") {
                Ok(()) => Ok(()),
                Err(err) if verify => Err(err.into()),
                Err(_) => Ok(()),
            }
        })();
        match online {
            Ok(()) => {
                if verify {
                    // Verify what actually landed on disk, read-only.
                    let check =
                        Connection::open_with_flags(dest, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                    verify_connection(&check)?;
                }
                // Durable before the caller renames it into place:
                // a power loss must not leave a torn file where a
                // verified backup/snapshot was reported.
                sync_file(dest)?;
                let wal = path_with_suffix(dest, "-wal");
                if wal.exists() {
                    sync_file(&wal)?;
                }
                Ok(())
            }
            Err(err) if !verify => self.raw_copy_into(dest).map_err(|raw_err| {
                DbError::InvalidData(format!(
                    "unverified backup failed: online backup: {err}; raw copy: {raw_err}"
                ))
            }),
            Err(err) => Err(err),
        }
    }

    /// Raw copy of the live database file (plus `-wal`, not the
    /// rebuildable `-shm`) into `dest`, truncating it. Last resort
    /// for a live file too corrupt for the online-backup API;
    /// the copy is exactly as damaged as the original.
    fn raw_copy_into(&self, dest: &Path) -> Result<()> {
        let live = self.path().ok_or_else(|| {
            DbError::InvalidData("no database file to raw-copy (in-memory)".into())
        })?;
        let _ = std::fs::remove_file(path_with_suffix(dest, "-wal"));
        let _ = std::fs::remove_file(path_with_suffix(dest, "-shm"));
        std::fs::copy(&live, dest)?;
        let live_wal = path_with_suffix(&live, "-wal");
        if live_wal.exists() {
            std::fs::copy(&live_wal, path_with_suffix(dest, "-wal"))?;
            sync_file(&path_with_suffix(dest, "-wal"))?;
        }
        sync_file(dest)
    }

    /// Restores the database from a backup file produced by
    /// [`Database::backup_to`] (or a pre-migration/pre-restore
    /// snapshot).
    ///
    /// Safety order: (1) the source is validated read-only in
    /// effect — integrity, foreign keys, schema version
    /// (`1..=CURRENT`; newer backups are rejected), exact schema
    /// fingerprint — before the live database is touched, so a
    /// corrupt or foreign file changes nothing; (2) the current
    /// database is snapshotted best-effort (kept next to the
    /// database file and returned in the report); (3) the backup
    /// is copied in via the online backup API, pragmas re-applied,
    /// older schemas migrated, and the result verified. If step 3
    /// fails at any point, the snapshot is copied back and the
    /// original error is returned — the snapshot file is never
    /// deleted on failure.
    ///
    /// A *damaged* live database does not block step 2 or the
    /// restore (DB-4): an unverifiable snapshot is kept renamed
    /// `*.unverified.bak`, and if no snapshot copy is possible at
    /// all the restore still proceeds (the report's snapshot is
    /// then `None`) — recovery must not be held hostage by the
    /// damage it is recovering from.
    ///
    /// Takes `&mut self`: restore is exclusive, and cannot run
    /// inside [`Database::transaction`].
    pub fn restore_from(&mut self, src: impl AsRef<Path>) -> Result<RestoreReport> {
        if self.in_transaction() {
            return Err(DbError::InvalidData(
                "cannot restore while a transaction is open".into(),
            ));
        }
        let src = src.as_ref();
        if let Some(live) = self.path() {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                if absolute(src) == absolute(&path_with_suffix(&live, suffix)) {
                    return Err(DbError::InvalidData(
                        "restore source is the live database file or its sidecar".into(),
                    ));
                }
            }
        }
        // (1) Validate the source before touching anything.
        // `open_existing` never creates a missing file and never
        // endangers the source's sidecars.
        let restored_schema_version = {
            let source = open_existing(src)?;
            verify_connection(&source)?
        };

        // (2) Snapshot the current database.
        let live_path = self.path();
        let (snapshot, keep_snapshot) = match &live_path {
            Some(live) => {
                let file_name = live
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "cinema.db".into());
                let parent = live
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map_or_else(|| PathBuf::from("."), PathBuf::from);
                let path = loop {
                    let candidate =
                        parent.join(format!("{file_name}.pre-restore-{}.bak", unique_suffix()));
                    match reserve_file(&candidate) {
                        Ok(()) => break candidate,
                        Err(DbError::Io(err))
                            if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(err) => return Err(err),
                    }
                };
                (path, true)
            }
            None => {
                let path = loop {
                    let candidate = std::env::temp_dir()
                        .join(format!("lighthouse-db-pre-restore-{}.bak", unique_suffix()));
                    match reserve_file(&candidate) {
                        Ok(()) => break candidate,
                        Err(DbError::Io(err))
                            if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(err) => return Err(err),
                    }
                };
                (path, false)
            }
        };
        // Best-effort, unverified snapshot (DB-4): verification
        // failure or even copy failure must not block restoring a
        // validated source over a damaged live database.
        let (snapshot, snapshot_verified) = match self.backup_into(&snapshot, false) {
            Ok(()) => {
                // `open_existing` so a raw `-wal` sidecar can be
                // replayed during verification without being
                // deleted on close if the snapshot is damaged.
                let verified = open_existing(&snapshot).and_then(|check| verify_connection(&check));
                match verified {
                    Ok(_) => (Some(snapshot), true),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "pre-restore snapshot could not be verified \
                             (live database may be damaged); keeping it \
                             as an unverified snapshot and restoring anyway"
                        );
                        let labelled = snapshot.with_extension("unverified.bak");
                        let labelled = match std::fs::rename(&snapshot, &labelled) {
                            Ok(()) => {
                                let wal = path_with_suffix(&snapshot, "-wal");
                                if wal.exists() {
                                    let _ =
                                        std::fs::rename(&wal, path_with_suffix(&labelled, "-wal"));
                                }
                                labelled
                            }
                            Err(_) => snapshot,
                        };
                        (Some(labelled), false)
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "pre-restore snapshot failed; restoring the \
                     validated source without a rollback snapshot"
                );
                let _ = std::fs::remove_file(&snapshot);
                let _ = std::fs::remove_file(path_with_suffix(&snapshot, "-wal"));
                (None, false)
            }
        };

        // (3) Copy the backup in, migrate, verify. Any failure
        // rolls back to the snapshot when there is one. The whole
        // replacement runs at synchronous=FULL (restored to NORMAL
        // afterwards whatever happens): a power loss mid-restore
        // must leave either the old or the new database, never a
        // torn mixture, and the success report must be durable.
        let attempt = (|| -> Result<()> {
            self.conn.pragma_update(None, "synchronous", "FULL")?;
            let inner = (|| -> Result<()> {
                {
                    let source = open_existing(src)?;
                    let backup = rusqlite::backup::Backup::new(&source, &mut self.conn)?;
                    backup.run_to_completion(128, Duration::from_millis(10), None)?;
                }
                crate::apply_pragmas(&self.conn)?;
                // apply_pragmas reset synchronous to NORMAL.
                self.conn.pragma_update(None, "synchronous", "FULL")?;
                migrations::migrate(&mut self.conn)?;
                verify_connection(&self.conn)?;
                // Fold the WAL into the main file so the restored
                // database is complete as a single file; busy
                // (another reader) is fine, the WAL stays valid.
                let _ = self
                    .conn
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                        row.get::<_, i64>(0)
                    });
                Ok(())
            })();
            let _ = self.conn.pragma_update(None, "synchronous", "NORMAL");
            inner
        })();

        match attempt {
            Ok(()) => {
                self.refresh_health_issue();
                // Retention bound: repeated restores must not
                // accumulate full-size snapshots forever. The
                // snapshot just taken and the restore source are
                // protected even past the cap.
                if keep_snapshot {
                    if let (Some(live), Some(snapshot)) = (&live_path, &snapshot) {
                        prune_pre_restore_best_effort(live, &[src, snapshot]);
                    }
                }
                let pre_restore_snapshot = match (keep_snapshot, snapshot) {
                    (true, snapshot) => snapshot,
                    (false, snapshot) => {
                        if let Some(snapshot) = &snapshot {
                            let _ = std::fs::remove_file(snapshot);
                            let _ = std::fs::remove_file(path_with_suffix(snapshot, "-wal"));
                        }
                        None
                    }
                };
                Ok(RestoreReport {
                    pre_restore_snapshot,
                    restored_schema_version,
                })
            }
            Err(err) => {
                let Some(snapshot) = snapshot else {
                    return Err(DbError::InvalidData(format!(
                        "restore failed ({err}) and no pre-restore \
                         snapshot could be taken of the damaged live database"
                    )));
                };
                // Roll back to the snapshot; keep the snapshot file
                // either way so recovery stays possible by hand. An
                // unverified (damaged-live) snapshot is copied back
                // as-is: requiring it to verify would report a
                // successful rollback to the original state as a
                // second failure.
                let rollback = (|| -> Result<()> {
                    let source = open_existing(&snapshot)?;
                    {
                        let backup = rusqlite::backup::Backup::new(&source, &mut self.conn)?;
                        backup.run_to_completion(128, Duration::from_millis(10), None)?;
                    }
                    if snapshot_verified {
                        crate::apply_pragmas(&self.conn)?;
                        verify_connection(&self.conn)?;
                    } else {
                        let _ = crate::apply_pragmas(&self.conn);
                    }
                    Ok(())
                })();
                // Bound snapshots on the failure path too:
                // retrying a failing restore is exactly how they
                // would otherwise accumulate (cf. DB-7).
                if keep_snapshot {
                    if let Some(live) = &live_path {
                        prune_pre_restore_best_effort(live, &[src, &snapshot]);
                    }
                }
                match rollback {
                    Ok(()) => {
                        self.refresh_health_issue();
                        Err(err)
                    }
                    Err(rollback_err) => Err(DbError::InvalidData(format!(
                        "restore failed ({err}) and rollback to snapshot {} \
                         also failed ({rollback_err}); snapshot kept for manual recovery",
                        snapshot.display()
                    ))),
                }
            }
        }
    }
}

/// Best-effort absolute path for same-file comparisons (no
/// symlink resolution beyond `canonicalize` when it succeeds).
fn absolute(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use lighthouse_core::Profile;

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lighthouse-db-backup-{tag}-{}", unique_suffix()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn backup_then_restore_round_trip_keeps_pre_restore_snapshot() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("cinema.db");
        let backup = dir.join("backup.db");
        let mut db = Database::open(&path).unwrap();
        db.create_profile(&Profile::new("Before"), 1).unwrap();
        db.backup_to(&backup).unwrap();
        assert_eq!(db.integrity_check().unwrap(), ["ok"]);
        assert_eq!(db.verify().unwrap(), CURRENT_VERSION);

        // Mutate, then restore the earlier state.
        db.create_profile(&Profile::new("After"), 2).unwrap();
        let report = db.restore_from(&backup).unwrap();
        assert_eq!(report.restored_schema_version, CURRENT_VERSION);
        let snapshot = report.pre_restore_snapshot.expect("file db keeps snapshot");
        assert!(snapshot.exists(), "pre-restore snapshot kept: {snapshot:?}");
        let names: Vec<String> = db
            .list_profiles()
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["Before"]);
        // The snapshot holds the pre-restore ("After") state and is
        // itself restorable — restore is undoable.
        db.restore_from(&snapshot).unwrap();
        assert_eq!(db.list_profiles().unwrap().len(), 2);
        // WAL re-applied after restore.
        let mode: String = db
            .connection()
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let _ = std::fs::remove_dir_all(&dir); // Windows keeps open databases
    }

    #[test]
    fn backup_overwrites_previous_backup_atomically() {
        let dir = temp_dir("overwrite");
        let backup = dir.join("nested").join("backup.db");
        let db = Database::open_in_memory().unwrap();
        db.create_profile(&Profile::new("One"), 1).unwrap();
        db.backup_to(&backup).unwrap();
        db.create_profile(&Profile::new("Two"), 2).unwrap();
        db.backup_to(&backup).unwrap();
        let restored = Database::open(&backup).unwrap();
        assert_eq!(restored.list_profiles().unwrap().len(), 2);
        // No temp files left behind.
        let leftovers: Vec<_> = std::fs::read_dir(backup.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir); // Windows keeps open databases
    }

    #[test]
    fn restore_rejects_corrupt_foreign_and_newer_sources_without_touching_live() {
        let dir = temp_dir("reject");
        let path = dir.join("cinema.db");
        let mut db = Database::open(&path).unwrap();
        db.create_profile(&Profile::new("Live"), 1).unwrap();

        // Garbage file.
        let garbage = dir.join("garbage.db");
        std::fs::write(&garbage, b"not sqlite at all, padding padding....").unwrap();
        assert!(db.restore_from(&garbage).is_err());

        // Valid SQLite, not ours (schema version 0).
        let foreign = dir.join("foreign.db");
        {
            let conn = Connection::open(&foreign).unwrap();
            conn.execute_batch("CREATE TABLE t (x)").unwrap();
        }
        assert!(matches!(
            db.restore_from(&foreign),
            Err(DbError::InvalidData(_))
        ));

        // Ours but from a newer build.
        let newer = dir.join("newer.db");
        db.backup_to(&newer).unwrap();
        {
            let conn = Connection::open(&newer).unwrap();
            conn.execute_batch("PRAGMA user_version = 999").unwrap();
        }
        assert!(matches!(
            db.restore_from(&newer),
            Err(DbError::UnsupportedSchemaVersion { found: 999, .. })
        ));

        // Claims current version but tables are missing.
        let hollow = dir.join("hollow.db");
        db.backup_to(&hollow).unwrap();
        {
            let conn = Connection::open(&hollow).unwrap();
            conn.execute_batch("PRAGMA foreign_keys=OFF; DROP TABLE profiles")
                .unwrap();
        }
        assert!(db.restore_from(&hollow).is_err());

        // Missing file: error, and not created as a side effect.
        let missing = dir.join("missing.db");
        assert!(db.restore_from(&missing).is_err());
        assert!(!missing.exists());

        // Live database untouched by every rejection, and no
        // pre-restore snapshots were written for rejected sources.
        assert_eq!(db.list_profiles().unwrap().len(), 1);
        let snapshots: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("pre-restore"))
            .collect();
        assert!(snapshots.is_empty(), "rejected restore wrote a snapshot");
        let _ = std::fs::remove_dir_all(&dir); // Windows keeps open databases
    }

    #[test]
    fn restore_into_memory_and_backup_refusals() {
        let dir = temp_dir("memory");
        let backup = dir.join("backup.db");
        let mut db = Database::open_in_memory().unwrap();
        db.create_profile(&Profile::new("Mem"), 1).unwrap();
        db.backup_to(&backup).unwrap();
        db.create_profile(&Profile::new("Extra"), 2).unwrap();
        let report = db.restore_from(&backup).unwrap();
        assert_eq!(report.pre_restore_snapshot, None);
        assert_eq!(db.list_profiles().unwrap().len(), 1);

        // Backup onto the live file / restore from it are refused.
        let path = dir.join("live.db");
        let mut file_db = Database::open(&path).unwrap();
        assert!(file_db.backup_to(&path).is_err());
        assert!(file_db.restore_from(&path).is_err());

        // Backup inside a transaction is refused.
        let inside: Result<()> = file_db.transaction(|db| {
            db.backup_to(dir.join("inside.db"))?;
            Ok(())
        });
        assert!(inside.is_err());
        let _ = std::fs::remove_dir_all(&dir); // Windows keeps open databases
    }

    #[test]
    fn restore_rejects_schema_mismatched_source_before_touching_live() {
        let dir = temp_dir("rollback");
        // Claims v1 but already carries the v2 manifest_json
        // column: the exact schema fingerprint (DB-2) rejects it
        // at validation, before any snapshot or live change —
        // previously this slipped through and only failed
        // mid-restore when the v2 ALTER collided.
        let poisoned = dir.join("poisoned.db");
        {
            let mut conn = Connection::open(&poisoned).unwrap();
            migrations::migrate_to(&mut conn, 1).unwrap();
            conn.execute_batch(
                "ALTER TABLE installed_extensions ADD COLUMN manifest_json TEXT; \
                 INSERT INTO profiles VALUES \
                 ('22222222-2222-4222-8222-222222222222','Poison',NULL,1,1)",
            )
            .unwrap();
        }
        let path = dir.join("cinema.db");
        let mut db = Database::open(&path).unwrap();
        db.create_profile(&Profile::new("Live"), 1).unwrap();
        assert!(db.restore_from(&poisoned).is_err());
        // Live state intact and usable, schema still current.
        let names: Vec<String> = db
            .list_profiles()
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["Live"]);
        assert_eq!(db.schema_version().unwrap(), CURRENT_VERSION);
        assert_eq!(db.verify().unwrap(), CURRENT_VERSION);
        // Rejected at validation: no snapshot was written.
        let snapshots: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.contains("pre-restore") && name.ends_with(".bak")
            })
            .collect();
        assert!(snapshots.is_empty(), "rejected restore wrote a snapshot");
        let _ = std::fs::remove_dir_all(&dir); // Windows keeps open databases
    }

    #[test]
    fn restore_older_schema_backup_migrates_it() {
        let dir = temp_dir("older");
        // Genuine v1 fixture via the migration machinery.
        let backup = dir.join("v1.db");
        {
            let mut conn = Connection::open(&backup).unwrap();
            migrations::migrate_to(&mut conn, 1).unwrap();
            conn.execute(
                "INSERT INTO profiles VALUES (?1, 'Old', NULL, 1, 1)",
                [uuid::Uuid::new_v4().to_string()],
            )
            .unwrap();
        }
        let mut db = Database::open_in_memory().unwrap();
        let report = db.restore_from(&backup).unwrap();
        assert_eq!(report.restored_schema_version, 1);
        assert_eq!(db.schema_version().unwrap(), CURRENT_VERSION);
        let profiles = db.list_profiles().unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].name, "Old");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn restore_rejects_stub_and_trigger_planted_sources() {
        // DB-2/DB-3: a backup must be a Cinema database, not merely
        // a SQLite file with our table names; planted triggers must
        // never reach the live database.
        let dir = temp_dir("planted");
        let path = dir.join("cinema.db");
        let mut db = Database::open(&path).unwrap();
        db.create_profile(&Profile::new("Live"), 1).unwrap();

        let planted = dir.join("planted.db");
        db.backup_to(&planted).unwrap();
        {
            let conn = Connection::open(&planted).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER evil AFTER INSERT ON profiles \
                 BEGIN DELETE FROM favorites; END; \
                 CREATE VIEW evil_view AS SELECT id FROM profiles; \
                 CREATE TABLE evil_table (x)",
            )
            .unwrap();
        }
        assert!(
            db.restore_from(&planted).is_err(),
            "trigger source must be rejected"
        );

        let stub = dir.join("stub.db");
        {
            let conn = Connection::open(&stub).unwrap();
            for table in [
                "profiles",
                "media_items",
                "seasons",
                "episodes",
                "watch_history",
                "playback_progress",
                "collections",
                "collection_items",
                "favorites",
                "installed_extensions",
                "extension_settings",
                "app_settings",
                "cached_metadata",
                "downloads",
                "continue_watching_dismissals",
                "smart_collections",
                "subtitle_sync_prefs",
            ] {
                conn.execute_batch(&format!("CREATE TABLE {table} (x)"))
                    .unwrap();
            }
            conn.execute_batch("PRAGMA user_version = 5").unwrap();
        }
        assert!(
            db.restore_from(&stub).is_err(),
            "stub source must be rejected"
        );

        // Live untouched, no trigger smuggled in.
        assert_eq!(db.list_profiles().unwrap().len(), 1);
        let triggers: i64 = db
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(triggers, 0);
        assert_eq!(db.verify().unwrap(), CURRENT_VERSION);
        let _ = std::fs::remove_dir_all(&dir); // Windows keeps open databases
    }

    fn good_backup(dir: &Path) -> PathBuf {
        let good_path = dir.join("good-live.db");
        let backup = dir.join("good.db");
        let db = Database::open(&good_path).unwrap();
        db.create_profile(&Profile::new("Good"), 1).unwrap();
        db.backup_to(&backup).unwrap();
        backup
    }

    #[test]
    fn restore_good_over_fk_orphan_live_keeps_unverified_snapshot() {
        // DB-4: damage in the live DB must not block recovery.
        let dir = temp_dir("orphan-live");
        let backup = good_backup(&dir);
        let path = dir.join("cinema.db");
        let mut db = Database::open(&path).unwrap();
        db.create_profile(&Profile::new("Live"), 1).unwrap();
        db.connection_mut()
            .execute_batch(
                "INSERT INTO media_items VALUES \
                 ('imdb','tt1','movie','M',2000,'[]',NULL,NULL,NULL,NULL,1,1); \
                 PRAGMA foreign_keys = OFF; \
                 INSERT INTO favorites VALUES ('no-such-profile','imdb','tt1',1)",
            )
            .unwrap();
        assert!(db.verify().is_err());
        // Verified backup still refuses the damaged source...
        assert!(db.backup_to(dir.join("verified.db")).is_err());
        // ...but the unverified forensic copy succeeds.
        let forensic = dir.join("forensic.db");
        db.backup_to_unverified(&forensic).unwrap();
        assert!(forensic.exists());

        let report = db
            .restore_from(&backup)
            .expect("restore over damaged live must succeed");
        let names: Vec<String> = db
            .list_profiles()
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["Good"]);
        assert_eq!(db.verify().unwrap(), CURRENT_VERSION);
        assert_eq!(db.health_issue(), None, "restore clears the health issue");
        // ...and the damaged pre-restore state is kept, labelled.
        let snapshot = report.pre_restore_snapshot.expect("snapshot kept");
        assert!(snapshot.exists());
        assert!(
            snapshot
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains("unverified"),
            "unverified snapshot must be labelled: {snapshot:?}"
        );
        let snap = Connection::open(&snapshot).unwrap();
        let favorites: i64 = snap
            .query_row("SELECT COUNT(*) FROM favorites", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            favorites, 1,
            "snapshot keeps the damaged rows for forensics"
        );
        let _ = std::fs::remove_dir_all(&dir); // Windows keeps open databases
    }

    #[test]
    fn restore_good_over_page_corrupt_live_succeeds() {
        // DB-4, page-corrupt form.
        let dir = temp_dir("corrupt-live");
        let backup = good_backup(&dir);
        let path = dir.join("cinema.db");
        let page_size: i64;
        {
            let mut db = Database::open(&path).unwrap();
            db.create_profile(&Profile::new("Live"), 1).unwrap();
            let filler = "x".repeat(2000);
            for i in 0..300 {
                db.connection_mut()
                    .execute(
                        "INSERT INTO media_items VALUES \
                         ('imdb',?1,'movie','M',2000,'[]',NULL,NULL,?2,NULL,1,1)",
                        rusqlite::params![format!("tt{i}"), filler],
                    )
                    .unwrap();
            }
            page_size = db
                .connection()
                .query_row("PRAGMA page_size", [], |row| row.get(0))
                .unwrap();
            db.connection_mut()
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
        }
        let mut bytes = std::fs::read(&path).unwrap();
        let page = page_size as usize;
        let start = (bytes.len() / 2 / page) * page;
        for byte in &mut bytes[start..start + 64] {
            *byte ^= 0xFF;
        }
        std::fs::write(&path, &bytes).unwrap();
        let _ = std::fs::remove_file(dir.join("cinema.db-wal"));
        let _ = std::fs::remove_file(dir.join("cinema.db-shm"));

        let mut db = Database::open(&path).expect("corrupt data pages still open");
        assert!(db.verify().is_err(), "corruption must fail verify");
        let forensic = dir.join("forensic.db");
        db.backup_to_unverified(&forensic)
            .expect("unverified copy of corrupt live must succeed");
        assert!(forensic.exists());
        let report = db
            .restore_from(&backup)
            .expect("restore over corrupt live must succeed");
        let names: Vec<String> = db
            .list_profiles()
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["Good"]);
        assert_eq!(db.verify().unwrap(), CURRENT_VERSION);
        let snapshot = report.pre_restore_snapshot.expect("snapshot kept");
        assert!(snapshot.exists(), "raw damaged copy kept: {snapshot:?}");
        let _ = std::fs::remove_dir_all(&dir); // Windows keeps open databases
    }

    #[test]
    fn probe_classifies_startup_states_without_mutating() {
        let dir = temp_dir("probe");

        // Missing: fresh start, and probing must not create it.
        let missing = dir.join("missing.db");
        let report = Database::probe_database_file(&missing);
        assert_eq!(report.status, DatabaseHealthStatus::Missing);
        assert_eq!(report.recovery_action, DatabaseRecoveryAction::StartFresh);
        assert!(!report.needs_banner());
        assert!(!missing.exists(), "probe created the database file");

        // Orphaned WAL sidecar with no main file (SU-5): damaged,
        // never a silent fresh start over it.
        let orphan = dir.join("orphan.db");
        std::fs::write(path_with_suffix(&orphan, "-wal"), b"wal-bytes").unwrap();
        let report = Database::probe_database_file(&orphan);
        assert_eq!(report.status, DatabaseHealthStatus::OrphanedSidecars);
        assert!(report.can_quarantine());
        assert!(report.needs_banner());

        // Zero-byte main file (SU-5): empty but suspicious.
        let empty = dir.join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        let report = Database::probe_database_file(&empty);
        assert_eq!(report.status, DatabaseHealthStatus::Empty);
        assert_eq!(
            report.recovery_action,
            DatabaseRecoveryAction::QuarantineAndStartFresh
        );

        // Valid empty SQLite (schema 0, no tables): safe fresh start.
        let blank = dir.join("blank.db");
        {
            let conn = Connection::open(&blank).unwrap();
            conn.execute_batch("CREATE TABLE t (x); DROP TABLE t")
                .unwrap();
        }
        let report = Database::probe_database_file(&blank);
        assert_eq!(report.status, DatabaseHealthStatus::Empty);
        assert_eq!(report.recovery_action, DatabaseRecoveryAction::StartFresh);

        // Garbage: corrupt, quarantine offered.
        let garbage = dir.join("garbage.db");
        std::fs::write(&garbage, b"not sqlite at all, padding padding....").unwrap();
        let report = Database::probe_database_file(&garbage);
        assert_eq!(report.status, DatabaseHealthStatus::Corrupt);
        assert!(report.can_quarantine());
        assert!(report.can_restore_backup());
        assert!(report.issue.is_some());

        // Populated foreign schema: unrecognized, quarantine offered.
        let foreign = dir.join("foreign.db");
        {
            let conn = Connection::open(&foreign).unwrap();
            conn.execute_batch("CREATE TABLE t (x)").unwrap();
        }
        let report = Database::probe_database_file(&foreign);
        assert_eq!(report.status, DatabaseHealthStatus::Unrecognized);
        assert!(report.can_quarantine());

        // Newer schema: update the app; quarantine must not strand it.
        let newer = dir.join("newer.db");
        {
            let db = Database::open(&newer).unwrap();
            db.create_profile(&Profile::new("New"), 1).unwrap();
        }
        {
            let conn = Connection::open(&newer).unwrap();
            conn.execute_batch("PRAGMA user_version = 999").unwrap();
        }
        let report = Database::probe_database_file(&newer);
        assert_eq!(report.status, DatabaseHealthStatus::NewerSchema);
        assert_eq!(report.schema_version, Some(999));
        assert_eq!(report.recovery_action, DatabaseRecoveryAction::UpdateApp);
        assert!(!report.can_quarantine());

        // Healthy current and older-schema: probe must not migrate.
        let older = dir.join("older.db");
        {
            let mut conn = Connection::open(&older).unwrap();
            migrations::migrate_to(&mut conn, 1).unwrap();
        }
        let report = Database::probe_database_file(&older);
        assert_eq!(report.status, DatabaseHealthStatus::Healthy);
        assert_eq!(report.schema_version, Some(1));
        assert!(report.is_healthy());
        let conn = Connection::open(&older).unwrap();
        assert_eq!(
            migrations::schema_version(&conn).unwrap(),
            1,
            "probe migrated"
        );
        drop(conn);

        // FK-orphan damage: openable but damaged, restore offered.
        let damaged = dir.join("damaged.db");
        {
            let mut db = Database::open(&damaged).unwrap();
            db.create_profile(&Profile::new("Live"), 1).unwrap();
            db.connection_mut()
                .execute_batch(
                    "INSERT INTO media_items VALUES \
                     ('imdb','tt1','movie','M',2000,'[]',NULL,NULL,NULL,NULL,1,1); \
                     PRAGMA foreign_keys = OFF; \
                     INSERT INTO favorites VALUES ('no-such-profile','imdb','tt1',1)",
                )
                .unwrap();
        }
        let report = Database::probe_database_file(&damaged);
        assert_eq!(report.status, DatabaseHealthStatus::Damaged);
        assert_eq!(
            report.recovery_action,
            DatabaseRecoveryAction::RestoreBackup
        );
        assert!(!report.can_quarantine());

        // A directory is unopenable and never quarantined away.
        let report = Database::probe_database_file(&dir);
        assert_eq!(report.status, DatabaseHealthStatus::Unopenable);
        assert!(!report.can_quarantine());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn quarantine_isolates_corrupt_db_and_sidecars_for_fresh_start() {
        let dir = temp_dir("quarantine");
        let path = dir.join("cinema.db");
        std::fs::write(&path, b"garbage-main").unwrap();
        std::fs::write(path_with_suffix(&path, "-wal"), b"garbage-wal").unwrap();
        std::fs::write(path_with_suffix(&path, "-shm"), b"garbage-shm").unwrap();

        let report = Database::quarantine_corrupt_database(&path).unwrap();
        assert_eq!(report.original_path, path);
        assert!(report.quarantined_path.exists());
        assert_eq!(
            std::fs::read(&report.quarantined_path).unwrap(),
            b"garbage-main"
        );
        assert_eq!(
            std::fs::read(path_with_suffix(&report.quarantined_path, "-wal")).unwrap(),
            b"garbage-wal",
            "wal must travel with the quarantined file"
        );
        assert_eq!(report.moved_sidecars.len(), 2);
        assert_eq!(report.retained_quarantines, 1);
        // Nothing left at the original path to pair with a fresh DB.
        assert!(!path.exists());
        assert!(!path_with_suffix(&path, "-wal").exists());
        assert!(!path_with_suffix(&path, "-shm").exists());
        // Fresh start now works.
        let db = Database::open(&path).unwrap();
        assert_eq!(db.health_issue(), None);
        drop(db);

        // Orphaned sidecars alone can be isolated too.
        let orphan = dir.join("orphan.db");
        std::fs::write(path_with_suffix(&orphan, "-wal"), b"orphan-wal").unwrap();
        let report = Database::quarantine_corrupt_database(&orphan).unwrap();
        assert!(!path_with_suffix(&orphan, "-wal").exists());
        assert_eq!(
            std::fs::read(path_with_suffix(&report.quarantined_path, "-wal")).unwrap(),
            b"orphan-wal"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn quarantine_refuses_healthy_newer_missing_and_openable_damaged() {
        let dir = temp_dir("quarantine-refuse");
        assert!(Database::quarantine_corrupt_database(dir.join("missing.db")).is_err());

        let healthy = dir.join("healthy.db");
        {
            let db = Database::open(&healthy).unwrap();
            db.create_profile(&Profile::new("Live"), 1).unwrap();
        }
        assert!(Database::quarantine_corrupt_database(&healthy).is_err());
        assert!(healthy.exists(), "healthy db must not be moved");

        let newer = dir.join("newer.db");
        {
            let db = Database::open(&newer).unwrap();
            drop(db);
            let conn = Connection::open(&newer).unwrap();
            conn.execute_batch("PRAGMA user_version = 999").unwrap();
        }
        assert!(Database::quarantine_corrupt_database(&newer).is_err());
        assert!(newer.exists(), "newer db must not be stranded");

        // Damaged-but-openable: restore_from is the path, not quarantine.
        let damaged = dir.join("damaged.db");
        {
            let mut db = Database::open(&damaged).unwrap();
            db.connection_mut()
                .execute_batch(
                    "INSERT INTO media_items VALUES \
                     ('imdb','tt1','movie','M',2000,'[]',NULL,NULL,NULL,NULL,1,1); \
                     PRAGMA foreign_keys = OFF; \
                     INSERT INTO favorites VALUES ('no-such-profile','imdb','tt1',1)",
                )
                .unwrap();
        }
        assert!(Database::quarantine_corrupt_database(&damaged).is_err());
        assert!(damaged.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn snapshot_retention_keeps_newest_and_never_touches_foreign_files() {
        let dir = temp_dir("retention");
        let path = dir.join("cinema.db");
        let mut snapshots = Vec::new();
        for i in 0..5 {
            let snap = dir.join(format!("cinema.db.pre-restore-100-{i}.bak"));
            std::fs::write(&snap, format!("snap-{i}")).unwrap();
            snapshots.push(snap);
        }
        let unverified = dir.join("cinema.db.pre-restore-100-9.unverified.bak");
        std::fs::write(&unverified, b"unverified").unwrap();
        std::fs::write(path_with_suffix(&snapshots[0], "-wal"), b"wal").unwrap();
        let foreign = dir.join("cinema.db.pre-restore-notes.txt");
        std::fs::write(&foreign, b"keep me").unwrap();
        let quarantine = dir.join("cinema.db.quarantine-100-1.bak");
        std::fs::write(&quarantine, b"quarantine").unwrap();

        let report = Database::prune_pre_restore_snapshots(&path, 2).unwrap();
        assert_eq!(report.kept.len(), 2);
        assert_eq!(report.removed.len(), 4);
        assert!(unverified.exists(), "newest snapshot kept");
        assert!(snapshots[4].exists(), "second-newest kept");
        assert!(!snapshots[0].exists());
        assert!(
            !path_with_suffix(&snapshots[0], "-wal").exists(),
            "snapshot sidecar pruned with it"
        );
        assert!(foreign.exists(), "foreign file untouched");
        assert!(
            quarantine.exists(),
            "quarantine not pruned by snapshot retention"
        );

        // keep=0 clamps to 1: the newest snapshot is never deleted.
        let report = Database::prune_pre_restore_snapshots(&path, 0).unwrap();
        assert_eq!(report.kept.len(), 1);
        assert!(unverified.exists());

        // Quarantine retention is explicit and separate.
        let quarantine2 = dir.join("cinema.db.quarantine-100-2.bak");
        std::fs::write(&quarantine2, b"quarantine2").unwrap();
        let report = Database::prune_quarantined_databases(&path, 1).unwrap();
        assert_eq!(report.kept, [quarantine2]);
        assert_eq!(report.removed, [quarantine]);
        assert!(
            unverified.exists(),
            "snapshot not pruned by quarantine retention"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn restore_database_file_recovers_unopenable_dest_atomically() {
        let dir = temp_dir("file-restore");
        let backup = good_backup(&dir);
        let path = dir.join("cinema.db");
        std::fs::write(&path, b"garbage-main-bytes").unwrap();
        std::fs::write(path_with_suffix(&path, "-wal"), b"stale-wal").unwrap();
        std::fs::write(path_with_suffix(&path, "-shm"), b"stale-shm").unwrap();
        // Probe (not Database::open, whose failed RW open would
        // delete the sidecars on close) confirms unopenable.
        assert_eq!(
            Database::probe_database_file(&path).status,
            DatabaseHealthStatus::Corrupt
        );

        let report = Database::restore_database_file(&backup, &path).unwrap();
        assert_eq!(report.restored_schema_version, CURRENT_VERSION);
        // Damaged original preserved as a labelled snapshot.
        let snapshot = report.pre_restore_snapshot.expect("snapshot kept");
        assert_eq!(std::fs::read(&snapshot).unwrap(), b"garbage-main-bytes");
        assert_eq!(
            std::fs::read(path_with_suffix(&snapshot, "-wal")).unwrap(),
            b"stale-wal",
            "snapshot wal preserved, not deleted by verification open"
        );
        assert!(
            snapshot
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains("unverified"),
            "garbage snapshot labelled: {snapshot:?}"
        );
        // Restored dest opens healthy; stale sidecars never paired.
        let db = Database::open(&path).unwrap();
        assert_eq!(db.health_issue(), None);
        assert_eq!(db.list_profiles().unwrap()[0].name, "Good");
        drop(db);

        // Missing dest: plain install, no snapshot.
        let fresh = dir.join("fresh.db");
        let report = Database::restore_database_file(&backup, &fresh).unwrap();
        assert_eq!(report.pre_restore_snapshot, None);
        assert_eq!(
            Database::open(&fresh)
                .unwrap()
                .list_profiles()
                .unwrap()
                .len(),
            1
        );

        // Corrupt source: dest untouched, no snapshot written.
        let garbage = dir.join("garbage.db");
        std::fs::write(&garbage, b"not sqlite at all, padding padding....").unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(Database::restore_database_file(&garbage, &path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // Source is a sidecar of the destination: refused.
        assert!(Database::restore_database_file(path_with_suffix(&path, "-wal"), &path).is_err());

        // Orphaned sidecars at dest: quarantine first, never pair them.
        let orphan = dir.join("orphan.db");
        std::fs::write(path_with_suffix(&orphan, "-wal"), b"orphan-wal").unwrap();
        assert!(Database::restore_database_file(&backup, &orphan).is_err());
        assert!(!orphan.exists());
        assert!(
            path_with_suffix(&orphan, "-wal").exists(),
            "orphan wal preserved"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn repeated_restores_bound_pre_restore_snapshots() {
        let dir = temp_dir("restore-retention");
        let backup = good_backup(&dir);
        let path = dir.join("cinema.db");
        let mut db = Database::open(&path).unwrap();
        db.create_profile(&Profile::new("Live"), 1).unwrap();
        let mut last_snapshot = None;
        for _ in 0..5 {
            let report = db.restore_from(&backup).unwrap();
            last_snapshot = report.pre_restore_snapshot;
        }
        let snapshots: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".pre-restore-"))
            .collect();
        assert!(
            snapshots.len() <= Database::MAX_PRE_RESTORE_SNAPSHOTS,
            "snapshots unbounded: {}",
            snapshots.len()
        );
        assert!(last_snapshot.unwrap().exists(), "newest snapshot kept");
        let _ = std::fs::remove_dir_all(&dir); // Windows keeps open databases
    }

    #[test]
    fn health_report_drives_banner_for_openable_damage() {
        let dir = temp_dir("health-report");
        let backup = good_backup(&dir);
        let path = dir.join("cinema.db");
        let mut db = Database::open(&path).unwrap();
        let report = db.health_report();
        assert!(report.is_healthy());
        assert!(!report.needs_banner());
        assert_eq!(report.path.as_deref(), Some(path.as_path()));

        db.connection_mut()
            .execute_batch(
                "INSERT INTO media_items VALUES \
                 ('imdb','tt1','movie','M',2000,'[]',NULL,NULL,NULL,NULL,1,1); \
                 PRAGMA foreign_keys = OFF; \
                 INSERT INTO favorites VALUES ('no-such-profile','imdb','tt1',1)",
            )
            .unwrap();
        let report = db.refresh_health_report();
        assert_eq!(report.status, DatabaseHealthStatus::Damaged);
        assert_eq!(
            report.recovery_action,
            DatabaseRecoveryAction::RestoreBackup
        );
        assert!(report.needs_banner());
        assert!(report.can_restore_backup());

        db.restore_from(&backup).unwrap();
        assert!(db.health_report().is_healthy(), "restore clears banner");
        // Restore must not leave the connection in FULL synchronous.
        let synchronous: i64 = db
            .connection()
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .unwrap();
        assert_eq!(synchronous, 1, "synchronous back to NORMAL after restore");
        let _ = std::fs::remove_dir_all(&dir); // Windows keeps open databases
    }

    #[test]
    fn backup_overwrite_never_pairs_new_file_with_stale_wal() {
        let dir = temp_dir("stale-wal");
        let backup = dir.join("backup.db");
        std::fs::write(&backup, b"old-backup").unwrap();
        std::fs::write(path_with_suffix(&backup, "-wal"), b"stale-wal").unwrap();
        std::fs::write(path_with_suffix(&backup, "-shm"), b"stale-shm").unwrap();
        let db = Database::open_in_memory().unwrap();
        db.create_profile(&Profile::new("One"), 1).unwrap();
        db.backup_to(&backup).unwrap();
        assert!(
            !path_with_suffix(&backup, "-wal").exists(),
            "stale wal removed"
        );
        assert!(
            !path_with_suffix(&backup, "-shm").exists(),
            "stale shm removed"
        );
        let restored = Database::open(&backup).unwrap();
        assert_eq!(restored.list_profiles().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir); // Windows keeps open databases
    }
}
