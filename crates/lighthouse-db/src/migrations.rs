//! Versioned schema migrations, tracked with `PRAGMA user_version`.
//!
//! Each migration is applied inside a transaction together with the
//! `user_version` bump, so a crash mid-migration leaves the database at
//! the previous version rather than half-migrated. Running [`migrate`]
//! on an up-to-date database is a no-op, which makes it safe (and
//! intended) to call on every open.
//!
//! To add a schema change: append a new `(version, sql)` entry with the
//! next version number and bump [`CURRENT_VERSION`]. Never edit a
//! migration that has shipped.
//!
//! Before migrating an existing file database to a newer version,
//! [`migrate`] writes a pre-migration backup snapshot next to the
//! database file via the SQLite online-backup API (the rusqlite
//! `backup` feature is kept deliberately for this). That snapshot is
//! the rollback path: `user_version` rejection is strict, so an older
//! build cannot open a migrated database. Fresh empty (version 0, no
//! tables) and in-memory databases are not snapshotted — there is
//! nothing to lose. A *populated* version-0 database (partial
//! restore, a tool resetting `user_version`, header damage zeroing
//! those bytes) is snapshotted first, then adopted if its shape
//! exactly matches a known schema version, or refused with a typed
//! error if it matches none — never migrated over blindly (DB-6).
//! Retained snapshots are capped at the newest
//! [`MAX_PRE_MIGRATION_SNAPSHOTS`] per from-version, so retrying a
//! deterministically failing migration cannot fill the disk with a
//! full copy per launch (DB-7).

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use crate::{DbError, Result};

/// Latest schema version this build knows how to migrate to.
pub const CURRENT_VERSION: i64 = 7;

/// Pre-migration snapshots retained per from-version (DB-7). The
/// newest is the rollback path; one older is kept in case the
/// newest was taken from an already-damaged state.
const MAX_PRE_MIGRATION_SNAPSHOTS: usize = 2;

/// All migrations in order: `(target_version, sql)`.
const MIGRATIONS: &[(i64, &str)] = &[
    (1, V1_SQL),
    (2, V2_SQL),
    (3, V3_SQL),
    (4, V4_SQL),
    (5, V5_SQL),
    (6, V6_SQL),
    (7, V7_SQL),
];

/// Applies every pending migration. Idempotent.
pub fn migrate(conn: &mut Connection) -> Result<()> {
    migrate_to(conn, CURRENT_VERSION)
}

/// Migrates to `target` (never above [`CURRENT_VERSION`]).
/// Production always targets current; the parameter exists so
/// tests can build genuine older-schema fixtures (e.g. a v1
/// backup to restore from).
pub(crate) fn migrate_to(conn: &mut Connection, target: i64) -> Result<()> {
    // A racing opener must wait for the winner's migration
    // transaction, not fail: guarantee a busy timeout even for
    // connections that did not come through `apply_pragmas`.
    let busy_ms: i64 = conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
    if busy_ms < 5_000 {
        conn.busy_timeout(Duration::from_secs(5))?;
    }
    let mut found: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    validate_found_version(found)?;
    let mut snapshotted = false;
    if found == 0 && has_schema_objects(conn)? {
        // DB-6: populated but claiming version 0. Snapshot before
        // touching anything, then — serialized against racing
        // openers — adopt it if its shape exactly matches a known
        // version (the data is intact, only the version stamp was
        // lost), or refuse with a typed error. Running V1 over
        // existing tables would brick it with a raw CREATE TABLE
        // dump and no snapshot.
        backup_before_migration(conn, 0)?;
        snapshotted = true;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        validate_found_version(current)?;
        if current != 0 {
            // A racing opener adopted/migrated it first.
            found = current;
        } else {
            match (1..=target).find(|&version| verify_schema(&tx, version).is_ok()) {
                Some(version) => {
                    tracing::warn!(
                        version,
                        "adopting populated database with user_version 0                          as schema v{version} (shape matches exactly)"
                    );
                    tx.execute_batch(&format!("PRAGMA user_version = {version}"))?;
                    tx.commit()?;
                    found = version;
                }
                None => {
                    return Err(DbError::InvalidData(
                        "database contains tables but claims schema version 0                          and its shape matches no known schema version;                          refusing to migrate over existing data (a                          pre-migration snapshot was written next to the                          database file)"
                            .into(),
                    ));
                }
            }
        }
    }
    if found >= 1 && found < target && !snapshotted {
        // Snapshot before touching anything; if the backup fails, abort
        // rather than migrate without a rollback path. A racing opener
        // may snapshot too (harmless duplicate) — what it must not do
        // is fail, which the re-read inside each transaction prevents.
        backup_before_migration(conn, found)?;
    }
    for &(version, sql) in MIGRATIONS {
        if version <= found || version > target {
            continue;
        }
        // BEGIN IMMEDIATE serializes migrators: the loser of a race
        // waits (busy_timeout), then re-reads `user_version` inside
        // the transaction and sees the winner's version instead of
        // re-applying DDL that already exists (DB-1).
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        validate_found_version(current)?;
        if current >= version {
            continue; // a racing opener already applied it; tx drops
        }
        if current != version - 1 {
            return Err(DbError::InvalidData(format!(
                "cannot apply schema migration v{version} from v{current}"
            )));
        }
        tracing::info!(version, "applying database migration");
        tx.execute_batch(sql)?;
        // PRAGMA doesn't accept bound parameters; `version` is our own
        // compile-time constant, never user input.
        tx.execute_batch(&format!("PRAGMA user_version = {version}"))?;
        tx.commit()?;
    }
    Ok(())
}

/// Whether the database contains any non-internal schema object
/// (table/index/view/trigger) — i.e. is populated at all.
fn has_schema_objects(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master          WHERE name NOT LIKE 'sqlite_%')",
        [],
        |row| row.get(0),
    )?)
}

fn validate_found_version(found: i64) -> Result<()> {
    if found < 0 {
        return Err(DbError::InvalidData(format!(
            "negative schema version {found}"
        )));
    }
    if found > CURRENT_VERSION {
        // Refuse to open a database written by a newer build: silently
        // "downgrading" could corrupt data we don't understand.
        return Err(DbError::UnsupportedSchemaVersion {
            found,
            supported: CURRENT_VERSION,
        });
    }
    Ok(())
}

/// Returns the schema version recorded in the database.
pub fn schema_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

/// Verifies the database schema at `version` is *exactly* the
/// schema the migrations define — not merely that tables with the
/// right names exist (DB-2/DB-3).
///
/// A reference schema is built in memory by applying the shipped
/// migrations up to `version`, and every `sqlite_master` object
/// (tables, indexes, and anything else) is compared by type, name,
/// owning table, and normalized definition SQL. That one comparison
/// covers columns, types, defaults, PKs, FKs, CHECKs, UNIQUEs and
/// index definitions, and it rejects foreign objects: no shipped
/// migration creates a trigger or view, so any trigger/view (or
/// extra table/index) in a file claiming to be a Cinema database —
/// e.g. a backup received from someone else — is rejected instead
/// of surviving restore and firing on later writes. Internal
/// `sqlite_%` objects (autoindexes, `sqlite_sequence`) are exempt;
/// the constraints behind them are in the table definitions.
///
/// Normalization (case/whitespace/quoting outside string literals)
/// keeps the check from depending on how a particular SQLite
/// version formatted an `ALTER TABLE` rewrite, while remaining
/// exact about the definition's tokens.
pub(crate) fn verify_schema(conn: &Connection, version: i64) -> Result<()> {
    if !(1..=CURRENT_VERSION).contains(&version) {
        return Err(DbError::InvalidData(format!(
            "cannot verify unknown schema version {version}"
        )));
    }
    let reference = reference_schema(version)?;
    let expected = schema_objects(&reference)?;
    let actual = schema_objects(conn)?;

    let mut problems: Vec<String> = Vec::new();
    for (key, definition) in &expected {
        match actual.get(key) {
            None => problems.push(format!("missing {} {}", key.0, key.1)),
            Some(actual_definition) if actual_definition != definition => {
                problems.push(format!("{} {} definition differs", key.0, key.1))
            }
            Some(_) => {}
        }
    }
    for key in actual.keys() {
        if !expected.contains_key(key) {
            problems.push(format!("unexpected {} {}", key.0, key.1));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        const MAX_LISTED: usize = 10;
        let listed = problems.len().min(MAX_LISTED);
        let mut message = format!(
            "database schema v{version} does not match the expected schema: {}",
            problems[..listed].join("; ")
        );
        if problems.len() > listed {
            message.push_str(&format!("; and {} more", problems.len() - listed));
        }
        Err(DbError::InvalidData(message))
    }
}

/// In-memory database with the shipped migrations applied up to
/// `version` — the reference shape for verification.
fn reference_schema(version: i64) -> Result<Connection> {
    let reference = Connection::open_in_memory()?;
    for &(migration_version, sql) in MIGRATIONS {
        if migration_version > version {
            break;
        }
        reference.execute_batch(sql)?;
    }
    Ok(reference)
}

/// Verifies stored values have the storage class their column
/// declares (DB-8). Tables are not `STRICT`, so wrong-typed
/// values (`year = 'abc'`, a BLOB profile id) store happily and
/// structural checks cannot see them; they then poison list
/// queries at read time. Expected classes come from the
/// reference schema's declared types via SQLite affinity rules,
/// so this stays correct as migrations add columns. One
/// aggregate scan per table; `verify()` already pays a full
/// `integrity_check`, and this never runs on the open path.
pub(crate) fn verify_column_types(conn: &Connection, version: i64) -> Result<()> {
    let reference = reference_schema(version)?;
    let mut tables_stmt = reference.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table'          AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )?;
    let tables: Vec<String> = tables_stmt
        .query_map([], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    drop(tables_stmt);

    let mut problems: Vec<String> = Vec::new();
    for table in &tables {
        let mut info_stmt =
            reference.prepare(&format!("PRAGMA table_info({})", quote_ident(table)))?;
        let columns: Vec<(String, String)> = info_stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, String>(2)?))
            })?
            .collect::<std::result::Result<_, _>>()?;
        drop(info_stmt);
        // (column, allowed typeof() values) for typed columns.
        let checks: Vec<(&String, &'static str)> = columns
            .iter()
            .filter_map(|(name, declared)| {
                let declared = declared.to_uppercase();
                let allowed = if declared.contains("INT") {
                    "'integer'"
                } else if declared.contains("CHAR")
                    || declared.contains("CLOB")
                    || declared.contains("TEXT")
                {
                    "'text'"
                } else if declared.contains("REAL")
                    || declared.contains("FLOA")
                    || declared.contains("DOUB")
                {
                    // REAL affinity may store lossless values as
                    // integers internally; both read back as f64.
                    "'real', 'integer'"
                } else if declared.contains("BLOB") || declared.is_empty() {
                    return None; // any storage class is legitimate
                } else {
                    "'integer', 'real'" // NUMERIC affinity
                };
                Some((name, allowed))
            })
            .collect();
        if checks.is_empty() {
            continue;
        }
        let sums = checks
            .iter()
            .map(|(name, allowed)| {
                format!(
                    "COALESCE(SUM({col} IS NOT NULL AND typeof({col}) NOT IN ({allowed})), 0)",
                    col = quote_ident(name)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let counts: Vec<i64> = conn.query_row(
            &format!("SELECT {sums} FROM {}", quote_ident(table)),
            [],
            |row| {
                (0..checks.len())
                    .map(|index| row.get(index))
                    .collect::<std::result::Result<Vec<i64>, _>>()
            },
        )?;
        for ((name, _), count) in checks.iter().zip(counts) {
            if count > 0 {
                problems.push(format!("{table}.{name} ({count} row(s))"));
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        const MAX_LISTED: usize = 10;
        let listed = problems.len().min(MAX_LISTED);
        let mut message = format!(
            "stored value type check failed: wrong-typed values in {}",
            problems[..listed].join("; ")
        );
        if problems.len() > listed {
            message.push_str(&format!("; and {} more", problems.len() - listed));
        }
        Err(DbError::InvalidData(message))
    }
}

/// Double-quoted SQL identifier (names come from our own
/// migrations, but quoting keeps this safe regardless).
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `(type, name) -> (owning table, normalized definition SQL)` for
/// every non-internal schema object.
type SchemaObjects = std::collections::BTreeMap<(String, String), (String, Option<String>)>;

fn schema_objects(conn: &Connection) -> Result<SchemaObjects> {
    let mut stmt = conn.prepare(
        "SELECT type, name, tbl_name, sql FROM sqlite_master \
         WHERE name NOT LIKE 'sqlite_%'",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;
    let mut objects = std::collections::BTreeMap::new();
    for row in rows {
        let (kind, name, table, sql) = row?;
        objects.insert((kind, name), (table, sql.as_deref().map(normalize_sql)));
    }
    Ok(objects)
}

/// Canonical token form of a definition SQL statement: identifiers
/// unquoted and lowercased, whitespace collapsed, string literals
/// preserved verbatim (CHECK/default values are case-sensitive).
fn normalize_sql(sql: &str) -> String {
    let mut tokens: Vec<String> = Vec::new();
    let mut chars = sql.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            ch if ch.is_whitespace() => {}
            '\'' => {
                let mut literal = String::from("'");
                loop {
                    match chars.next() {
                        Some('\'') if chars.peek() == Some(&'\'') => {
                            literal.push_str("''");
                            chars.next();
                        }
                        Some('\'') => {
                            literal.push('\'');
                            break;
                        }
                        Some(other) => literal.push(other),
                        None => break,
                    }
                }
                tokens.push(literal);
            }
            '"' | '`' | '[' => {
                let close = if ch == '[' { ']' } else { ch };
                let mut ident = String::new();
                for other in chars.by_ref() {
                    if other == close {
                        break;
                    }
                    ident.push(other);
                }
                tokens.push(ident.to_lowercase());
            }
            ch if ch.is_alphanumeric() || ch == '_' || ch == '$' => {
                let mut word = String::new();
                word.push(ch);
                while let Some(&next) = chars.peek() {
                    if next.is_alphanumeric() || next == '_' || next == '$' {
                        word.push(next);
                        chars.next();
                    } else {
                        break;
                    }
                }
                tokens.push(word.to_lowercase());
            }
            other => tokens.push(other.to_string()),
        }
    }
    if tokens.last().is_some_and(|token| token == ";") {
        tokens.pop();
    }
    let mut out = String::new();
    for token in &tokens {
        if !out.is_empty()
            && !matches!(token.as_str(), ")" | "," | ";" | ".")
            && !out.ends_with(['(', '.'])
        {
            out.push(' ');
        }
        out.push_str(token);
    }
    out
}

/// Writes a pre-migration snapshot of a file database that is about to
/// move from `found` to [`CURRENT_VERSION`], returning its path.
///
/// The snapshot is a sibling file named
/// `<db-file>.pre-v<found>-to-v<current>-<unix-seconds>.bak` (with a
/// numeric suffix if that name is taken) and is produced with the
/// SQLite online-backup API, so it is consistent even in WAL mode
/// with un-checkpointed pages. Returns `None` — and writes nothing —
/// for in-memory/temporary databases. Callers decide whether a
/// snapshot is warranted: fresh *empty* databases never reach here,
/// but a populated version-0 database does (DB-6). After writing,
/// older snapshots for the same from-version are pruned to
/// [`MAX_PRE_MIGRATION_SNAPSHOTS`] (DB-7).
fn backup_before_migration(conn: &Connection, found: i64) -> Result<Option<PathBuf>> {
    if found < 0 {
        return Ok(None);
    }
    let Some(db_path) = conn.path() else {
        return Ok(None);
    };
    if db_path.is_empty() || db_path == ":memory:" {
        return Ok(None);
    }
    let db_path = PathBuf::from(db_path);
    let Some(file_name) = db_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return Ok(None);
    };
    let parent = db_path
        .parent()
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());

    // Reserve a fresh name first: the backup API would happily
    // overwrite an existing database file, and a snapshot must never
    // clobber an earlier one.
    let mut attempt = 0_u32;
    let backup_path = loop {
        let suffix = if attempt == 0 {
            String::new()
        } else {
            format!("-{attempt}")
        };
        let candidate = parent.join(format!(
            "{file_name}.pre-v{found}-to-v{CURRENT_VERSION}-{stamp}{suffix}.bak"
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_reserved) => break candidate,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => attempt += 1,
            Err(err) => return Err(err.into()),
        }
    };

    let backup_result = (|| -> Result<()> {
        // An empty file is a valid empty SQLite database to back up into.
        let mut dst = Connection::open(&backup_path)?;
        let backup = rusqlite::backup::Backup::new(conn, &mut dst)?;
        backup.run_to_completion(128, Duration::from_millis(10), None)?;
        Ok(())
    })();
    if let Err(err) = backup_result {
        // Don't leave a partial snapshot behind to be mistaken for a
        // restorable one.
        let _ = std::fs::remove_file(&backup_path);
        return Err(err);
    }
    tracing::info!(
        from_version = found,
        to_version = CURRENT_VERSION,
        backup = %backup_path.file_name().unwrap_or_default().to_string_lossy(),
        "wrote pre-migration database backup"
    );
    prune_pre_migration_snapshots(&parent, &file_name, found, &backup_path);
    Ok(Some(backup_path))
}

/// Deletes all but the newest [`MAX_PRE_MIGRATION_SNAPSHOTS`]
/// pre-migration snapshots for `found` next to the database
/// (DB-7), always keeping `just_written`. Best-effort: a snapshot
/// that cannot be deleted (open elsewhere, permissions) is left
/// for the next attempt rather than failing the migration.
fn prune_pre_migration_snapshots(
    parent: &std::path::Path,
    file_name: &str,
    found: i64,
    just_written: &std::path::Path,
) {
    let prefix = format!("{file_name}.pre-v{found}-to-v");
    let mut snapshots: Vec<(SystemTime, PathBuf)> = match std::fs::read_dir(parent) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name().is_some_and(|name| {
                    let name = name.to_string_lossy();
                    name.starts_with(&prefix) && name.ends_with(".bak")
                })
            })
            .map(|path| {
                let modified = std::fs::metadata(&path)
                    .and_then(|meta| meta.modified())
                    .unwrap_or(UNIX_EPOCH);
                (modified, path)
            })
            .collect(),
        Err(_) => return,
    };
    // Newest first; name breaks same-instant ties (the numeric
    // suffix grows within a second, but plain name order is only
    // a tie-break — mtime is the real signal).
    snapshots.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut kept = 0_usize;
    for (_, path) in snapshots {
        if path == just_written || kept < MAX_PRE_MIGRATION_SNAPSHOTS {
            kept += 1;
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            tracing::info!(
                snapshot = %path.file_name().unwrap_or_default().to_string_lossy(),
                "pruned old pre-migration snapshot (retention cap)"
            );
        }
    }
}

/// V1: initial schema.
///
/// Conventions:
/// - Media identity is the composite `(provider, external_id)` pair from
///   `lighthouse_core::MediaId`, used as primary/foreign key throughout.
/// - Per-episode rows carry `episode_key` (`'s01e02'`, or `''` for the
///   movie/series-level row) as a `NOT NULL` column so UNIQUE/PK
///   constraints actually bite — SQLite treats NULLs as distinct.
/// - Timestamps are Unix seconds (`INTEGER`), supplied by callers.
/// - JSON columns (`*_json`) hold small structured values (genres,
///   settings) that never need SQL-side querying.
const V1_SQL: &str = r#"
CREATE TABLE profiles (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    avatar_url TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE media_items (
    provider     TEXT NOT NULL,
    external_id  TEXT NOT NULL,
    kind         TEXT NOT NULL CHECK (kind IN ('movie', 'series', 'episode', 'channel')),
    title        TEXT NOT NULL,
    year         INTEGER,
    genres_json  TEXT NOT NULL DEFAULT '[]',
    poster_url   TEXT,
    backdrop_url TEXT,
    description  TEXT,
    rating       REAL,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    PRIMARY KEY (provider, external_id)
);
CREATE INDEX idx_media_items_kind ON media_items (kind);
CREATE INDEX idx_media_items_title ON media_items (title);

CREATE TABLE seasons (
    provider    TEXT NOT NULL,
    external_id TEXT NOT NULL,
    number      INTEGER NOT NULL,
    title       TEXT,
    poster_url  TEXT,
    PRIMARY KEY (provider, external_id, number),
    FOREIGN KEY (provider, external_id)
        REFERENCES media_items (provider, external_id) ON DELETE CASCADE
);

CREATE TABLE episodes (
    provider       TEXT NOT NULL,
    external_id    TEXT NOT NULL,
    season_number  INTEGER NOT NULL,
    episode_number INTEGER NOT NULL,
    title          TEXT NOT NULL,
    description    TEXT,
    runtime_secs   INTEGER,
    air_date       TEXT,
    thumbnail_url  TEXT,
    PRIMARY KEY (provider, external_id, season_number, episode_number),
    FOREIGN KEY (provider, external_id, season_number)
        REFERENCES seasons (provider, external_id, number) ON DELETE CASCADE
);

CREATE TABLE watch_history (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    profile_id     TEXT NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    provider       TEXT NOT NULL,
    external_id    TEXT NOT NULL,
    episode_key    TEXT NOT NULL DEFAULT '',
    season_number  INTEGER,
    episode_number INTEGER,
    position_secs  REAL NOT NULL DEFAULT 0,
    duration_secs  REAL NOT NULL DEFAULT 0,
    watched_at     INTEGER NOT NULL,
    FOREIGN KEY (provider, external_id)
        REFERENCES media_items (provider, external_id) ON DELETE CASCADE
);
CREATE INDEX idx_watch_history_profile_time ON watch_history (profile_id, watched_at DESC);
CREATE INDEX idx_watch_history_media ON watch_history (provider, external_id);

CREATE TABLE playback_progress (
    profile_id     TEXT NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    provider       TEXT NOT NULL,
    external_id    TEXT NOT NULL,
    episode_key    TEXT NOT NULL DEFAULT '',
    season_number  INTEGER,
    episode_number INTEGER,
    position_secs  REAL NOT NULL,
    duration_secs  REAL NOT NULL,
    updated_at     INTEGER NOT NULL,
    PRIMARY KEY (profile_id, provider, external_id, episode_key),
    FOREIGN KEY (provider, external_id)
        REFERENCES media_items (provider, external_id) ON DELETE CASCADE
);
CREATE INDEX idx_playback_progress_profile_time
    ON playback_progress (profile_id, updated_at DESC);

CREATE TABLE collections (
    id          TEXT PRIMARY KEY,
    profile_id  TEXT NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    description TEXT,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    UNIQUE (profile_id, name)
);
CREATE INDEX idx_collections_profile ON collections (profile_id);

CREATE TABLE collection_items (
    collection_id TEXT NOT NULL REFERENCES collections (id) ON DELETE CASCADE,
    provider      TEXT NOT NULL,
    external_id   TEXT NOT NULL,
    position      INTEGER NOT NULL DEFAULT 0,
    added_at      INTEGER NOT NULL,
    PRIMARY KEY (collection_id, provider, external_id),
    FOREIGN KEY (provider, external_id)
        REFERENCES media_items (provider, external_id) ON DELETE CASCADE
);
CREATE INDEX idx_collection_items_order ON collection_items (collection_id, position);

CREATE TABLE favorites (
    profile_id  TEXT NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    provider    TEXT NOT NULL,
    external_id TEXT NOT NULL,
    added_at    INTEGER NOT NULL,
    PRIMARY KEY (profile_id, provider, external_id),
    FOREIGN KEY (provider, external_id)
        REFERENCES media_items (provider, external_id) ON DELETE CASCADE
);
CREATE INDEX idx_favorites_profile_time ON favorites (profile_id, added_at DESC);

CREATE TABLE installed_extensions (
    id            TEXT PRIMARY KEY,
    name          TEXT NOT NULL,
    version       TEXT NOT NULL,
    manifest_url  TEXT,
    transport_url TEXT,
    enabled       INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    installed_at  INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);

CREATE TABLE extension_settings (
    extension_id TEXT NOT NULL
        REFERENCES installed_extensions (id) ON DELETE CASCADE,
    key          TEXT NOT NULL,
    value_json   TEXT NOT NULL,
    updated_at   INTEGER NOT NULL,
    PRIMARY KEY (extension_id, key)
);

CREATE TABLE app_settings (
    key        TEXT PRIMARY KEY,
    value_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE cached_metadata (
    cache_key    TEXT PRIMARY KEY,
    payload_json TEXT NOT NULL,
    fetched_at   INTEGER NOT NULL,
    expires_at   INTEGER NOT NULL
);
CREATE INDEX idx_cached_metadata_expiry ON cached_metadata (expires_at);

CREATE TABLE downloads (
    id               TEXT PRIMARY KEY,
    profile_id       TEXT REFERENCES profiles (id) ON DELETE SET NULL,
    provider         TEXT NOT NULL,
    external_id      TEXT NOT NULL,
    source_url       TEXT NOT NULL,
    local_path       TEXT,
    status           TEXT NOT NULL DEFAULT 'queued'
        CHECK (status IN ('queued', 'downloading', 'paused',
                          'completed', 'failed', 'cancelled')),
    bytes_total      INTEGER,
    bytes_downloaded INTEGER NOT NULL DEFAULT 0,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    FOREIGN KEY (provider, external_id)
        REFERENCES media_items (provider, external_id) ON DELETE CASCADE
);
CREATE INDEX idx_downloads_status ON downloads (status);
CREATE INDEX idx_downloads_profile ON downloads (profile_id);
"#;

/// V2: store the raw addon manifest JSON on the install record, so the
/// catalog/meta definitions an extension declared are available offline
/// (and exactly as fetched, unknown fields included).
const V2_SQL: &str = r#"
ALTER TABLE installed_extensions ADD COLUMN manifest_json TEXT;
"#;

/// V3: covering indexes for the continue-watching / library queries,
/// plus the continue-watching dismissal tombstone. Index changes and
/// dismissal only — no schema for unshipped features (downloads,
/// profiles, calendar, … get their own migration when they ship).
///
/// Index rationale (swarm 13): `continue_watching` previously scanned
/// `playback_progress` and sorted, because the single implicit profile
/// makes `profile_id = ?` non-selective and the old index covered
/// neither the filter nor the tie-break columns. The covering index
/// below matches the query's `ORDER BY` exactly and carries the filter
/// columns, so the planner walks it newest-first and stops at `LIMIT`.
/// SQLite has no `INCLUDE (...)`; covering means payload columns as
/// trailing key columns. The favorites / collection-items / collections
/// indexes likewise cover their list queries and kill their temp
/// B-tree sorts. The two `media_items` indexes were used by no query.
const V3_SQL: &str = r#"
DROP INDEX idx_media_items_kind;
DROP INDEX idx_media_items_title;

DROP INDEX idx_playback_progress_profile_time;
CREATE INDEX idx_playback_progress_cw ON playback_progress
    (profile_id, updated_at DESC, provider, external_id, episode_key,
     position_secs, duration_secs, season_number, episode_number);

DROP INDEX idx_favorites_profile_time;
CREATE INDEX idx_favorites_profile_time ON favorites
    (profile_id, added_at DESC, provider, external_id);

DROP INDEX idx_collection_items_order;
CREATE INDEX idx_collection_items_order ON collection_items
    (collection_id, position, added_at, provider, external_id);

DROP INDEX idx_collections_profile;
CREATE INDEX idx_collections_profile ON collections
    (profile_id, created_at, name);

-- Dismissal tombstone (swarm 32): "remove from continue watching"
-- must not delete progress (that loses the resume point, and deleting
-- a finished row makes next-up recompute the same card). One row per
-- dismissed card; `episode_key = ''` is the movie/series-level card,
-- otherwise it is the card's episode. `position_secs` snapshots the
-- progress at dismissal so the card can resurface once playback has
-- advanced well beyond it. Undo is deleting the tombstone.
CREATE TABLE continue_watching_dismissals (
    profile_id    TEXT NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    provider      TEXT NOT NULL,
    external_id   TEXT NOT NULL,
    episode_key   TEXT NOT NULL DEFAULT '',
    position_secs REAL NOT NULL DEFAULT 0,
    dismissed_at  INTEGER NOT NULL,
    PRIMARY KEY (profile_id, provider, external_id, episode_key),
    FOREIGN KEY (provider, external_id)
        REFERENCES media_items (provider, external_id) ON DELETE CASCADE
);
"#;

/// V4: smart collections (swarm doc 17, own table rather than a
/// `kind` column on `collections`: manual and smart collections
/// have disjoint invariants — item rows vs a rule set — and separate
/// tables make the wrong state unrepresentable instead of a CHECK
/// SQLite cannot add via ALTER anyway). Membership is never
/// materialized: `rules_json` is a versioned
/// `lighthouse_core::SmartCollectionRules` document evaluated at read
/// time over the owning profile's library. Name is unique per
/// profile, matching manual collections; deleting a profile
/// cascades. No other schema: statistics (doc 33) is computed from
/// existing history/progress and persists nothing.
const V4_SQL: &str = r#"
CREATE TABLE smart_collections (
    id         TEXT PRIMARY KEY,
    profile_id TEXT NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    rules_json TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (profile_id, name)
);
CREATE INDEX idx_smart_collections_profile
    ON smart_collections (profile_id, created_at, name);
"#;

/// V5: scoped subtitle-timing persistence (FINISHING W1a).
///
/// One row per exact scope — (profile, media, episode,
/// source/stream fingerprint, subtitle track key, canonical
/// language) — so a correction dialled in for one release/track
/// cannot leak onto another title, episode, source, or track:
/// restore is an exact-match primary-key lookup with no
/// fallback. `language` is `''` (never NULL) when the track
/// reported none, so the PK actually bites. Timing is exact
/// integers: constant `delay_ms` plus progressive-drift
/// `rate_micro` (1_000_000 = x1.0; micro precision because milli
/// rounding of an fps preset is ~2 s wrong over a two-hour
/// film). CHECKs mirror `lighthouse_core::SubtitleTiming` bounds as
/// a backstop. Identity timings are not stored (saving one
/// deletes the row). Deleting a profile or media item cascades.
const V5_SQL: &str = r#"
CREATE TABLE subtitle_sync_prefs (
    profile_id         TEXT NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    provider           TEXT NOT NULL,
    external_id        TEXT NOT NULL,
    episode_key        TEXT NOT NULL DEFAULT '',
    source_fingerprint TEXT NOT NULL,
    subtitle_track_key TEXT NOT NULL,
    language           TEXT NOT NULL DEFAULT '',
    delay_ms           INTEGER NOT NULL DEFAULT 0
        CHECK (delay_ms BETWEEN -60000 AND 60000),
    rate_micro         INTEGER NOT NULL DEFAULT 1000000
        CHECK (rate_micro BETWEEN 500000 AND 2000000),
    updated_at         INTEGER NOT NULL,
    PRIMARY KEY (profile_id, provider, external_id, episode_key,
                 source_fingerprint, subtitle_track_key, language),
    FOREIGN KEY (provider, external_id)
        REFERENCES media_items (provider, external_id) ON DELETE CASCADE
);
"#;

/// V6: persisted metadata provenance (challenge-provenance P-1).
///
/// One row per (media, source) attribution, so alternate sources
/// for a title coexist instead of last-writer-wins erasing who
/// supplied the stored metadata. Media identity is the usual
/// composite `(provider, external_id)` library key. `addon_id`
/// is `''` (never NULL, so the PK bites) for non-addon sources;
/// the CHECK ties it to `source_kind` both ways, so an addon
/// attribution always names its addon and a manual/local one
/// never invents one. `locked` marks the single pinned source
/// (fix-match / locked override, P-2): the partial unique index
/// makes a second locked row for the same title unrepresentable,
/// so refresh precedence never has to guess which lock wins.
/// `updated_at` is Unix seconds, when this attribution was last
/// recorded/confirmed — the freshness input P-7 needs.
///
/// Deliberately no FK to `installed_extensions`: uninstalling an
/// addon must not erase attribution, or orphaned metadata can
/// neither be named nor selectively purged (P-8). Deleting the
/// media item cascades, like every other per-media table.
/// Additive only: no existing table or row is touched, and
/// re-running [`migrate`] at v6 is a no-op.
const V6_SQL: &str = r#"
CREATE TABLE media_provenance (
    provider    TEXT NOT NULL,
    external_id TEXT NOT NULL,
    addon_id    TEXT NOT NULL DEFAULT '',
    source_kind TEXT NOT NULL
        CHECK (source_kind IN ('addon_catalog', 'addon_meta',
                               'local_library', 'manual')),
    locked      INTEGER NOT NULL DEFAULT 0 CHECK (locked IN (0, 1)),
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (provider, external_id, addon_id, source_kind),
    CHECK ((source_kind IN ('addon_catalog', 'addon_meta')
            AND addon_id <> '')
           OR (source_kind IN ('local_library', 'manual')
               AND addon_id = '')),
    FOREIGN KEY (provider, external_id)
        REFERENCES media_items (provider, external_id) ON DELETE CASCADE
);
-- Per-addon lookup: name/purge/re-route everything one addon
-- supplied, including after it is uninstalled (P-8).
CREATE INDEX idx_media_provenance_addon
    ON media_provenance (addon_id, provider, external_id);
-- At most one locked (pinned) source per title (P-2).
CREATE UNIQUE INDEX idx_media_provenance_one_locked
    ON media_provenance (provider, external_id) WHERE locked = 1;
-- Freshness/health scans by source kind, newest first (P-7/P-9).
CREATE INDEX idx_media_provenance_source_updated
    ON media_provenance (source_kind, updated_at DESC);
"#;

/// V7: per-extension health bookkeeping (Team 14 install audit).
///
/// One row per installed extension, created on the first recorded
/// outcome: last checked/success/failure timestamps, the
/// consecutive-failure count since the last success, and the last
/// failure's coarse category. The category is a closed CHECK list,
/// never free text — addon error strings can embed config-token
/// URLs, and health must not become a second secret store. The FK
/// cascades on uninstall (unlike provenance attribution, health of
/// a removed addon is meaningless), and token erasure clears the
/// table alongside settings/cache. Additive only: no existing
/// table or row is touched, and re-running [`migrate`] at v7 is a
/// no-op. Recording health never changes `enabled`; degraded/
/// circuit-breaker policy is the fan-out caller's.
const V7_SQL: &str = r#"
CREATE TABLE extension_health (
    extension_id         TEXT PRIMARY KEY
        REFERENCES installed_extensions (id) ON DELETE CASCADE,
    last_checked_at      INTEGER NOT NULL CHECK (last_checked_at >= 0),
    last_success_at      INTEGER CHECK (last_success_at >= 0),
    last_failure_at      INTEGER CHECK (last_failure_at >= 0),
    consecutive_failures INTEGER NOT NULL DEFAULT 0
        CHECK (consecutive_failures BETWEEN 0 AND 1000000),
    last_error_kind      TEXT CHECK (last_error_kind IN (
        'network', 'timeout', 'http_status', 'invalid_response',
        'invalid_manifest', 'response_too_large', 'unsupported',
        'unknown'))
);
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    const PROFILE_ID: &str = "11111111-1111-4111-8111-111111111111";
    const COLLECTION_ID: &str = "22222222-2222-4222-8222-222222222222";
    const DOWNLOAD_ID: &str = "33333333-3333-4333-8333-333333333333";

    /// Applies migrations up to `target` exactly as shipped, so tests
    /// can build a genuine older-version fixture.
    fn apply_up_to(conn: &mut Connection, target: i64) {
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        let found = schema_version(conn).unwrap();
        for &(version, sql) in MIGRATIONS {
            if version > target {
                break;
            }
            if version <= found {
                continue;
            }
            let tx = conn.transaction().unwrap();
            tx.execute_batch(sql).unwrap();
            tx.execute_batch(&format!("PRAGMA user_version = {version}"))
                .unwrap();
            tx.commit().unwrap();
        }
    }

    /// One row (or two) in every v2 table.
    fn seed_v2(conn: &Connection) {
        conn.execute_batch(&format!(
            r#"
            INSERT INTO profiles VALUES
                ('{PROFILE_ID}', 'Alex', NULL, 1700000000, 1700000000);
            INSERT INTO media_items VALUES
                ('imdb', 'tt0133093', 'movie', 'The Matrix', 1999, '["Sci-Fi"]',
                 'https://example.com/p.jpg', NULL, 'A hacker learns.', 8.7,
                 1700000000, 1700000000),
                ('imdb', 'tt0903747', 'series', 'Breaking Bad', 2008, '["Drama"]',
                 NULL, NULL, NULL, 9.5, 1700000000, 1700000000);
            INSERT INTO seasons VALUES ('imdb', 'tt0903747', 1, 'Season 1', NULL);
            INSERT INTO episodes VALUES
                ('imdb', 'tt0903747', 1, 1, 'Pilot', NULL, 3480, '2008-01-20', NULL);
            INSERT INTO watch_history
                (profile_id, provider, external_id, episode_key, position_secs,
                 duration_secs, watched_at)
                VALUES ('{PROFILE_ID}', 'imdb', 'tt0133093', '', 8160, 8160, 1700000100);
            INSERT INTO playback_progress VALUES
                ('{PROFILE_ID}', 'imdb', 'tt0133093', '', NULL, NULL,
                 1800, 8160, 1700000200),
                ('{PROFILE_ID}', 'imdb', 'tt0903747', 's01e01', 1, 1,
                 600, 3480, 1700000300);
            INSERT INTO collections VALUES
                ('{COLLECTION_ID}', '{PROFILE_ID}', 'Watchlist', NULL,
                 1700000000, 1700000000);
            INSERT INTO collection_items VALUES
                ('{COLLECTION_ID}', 'imdb', 'tt0133093', 0, 1700000400);
            INSERT INTO favorites VALUES
                ('{PROFILE_ID}', 'imdb', 'tt0133093', 1700000500);
            INSERT INTO installed_extensions VALUES
                ('org.example.addon', 'Example', '1.0.0',
                 'https://example.com/manifest.json', 'https://example.com',
                 1, 1700000000, 1700000000, '{{"id":"org.example.addon"}}');
            INSERT INTO extension_settings VALUES
                ('org.example.addon', 'quality', '"1080p"', 1700000600);
            INSERT INTO app_settings VALUES ('theme', '"dark"', 1700000700);
            INSERT INTO cached_metadata VALUES
                ('meta:imdb:tt0133093', '{{"title":"The Matrix"}}',
                 1700000000, 1700003600);
            INSERT INTO downloads VALUES
                ('{DOWNLOAD_ID}', '{PROFILE_ID}', 'imdb', 'tt0133093',
                 'https://example.com/matrix.mp4', NULL, 'queued',
                 NULL, 0, 1700000000, 1700000000);
            "#
        ))
        .unwrap();
    }

    fn table_counts(conn: &Connection) -> Vec<(String, i64)> {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' \
                 AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .unwrap();
        let names: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|name| name.unwrap())
            .collect();
        names
            .into_iter()
            .map(|name| {
                let count: i64 = conn
                    .query_row(&format!("SELECT COUNT(*) FROM {name}"), [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                (name, count)
            })
            .collect()
    }

    fn index_names(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'index' \
                 AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .map(|name| name.unwrap())
            .collect()
    }

    #[test]
    fn migrate_v2_to_v3_preserves_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply_up_to(&mut conn, 2);
        seed_v2(&conn);
        let before = table_counts(&conn);
        assert_eq!(schema_version(&conn).unwrap(), 2);

        apply_up_to(&mut conn, 3);

        assert_eq!(schema_version(&conn).unwrap(), 3);
        // Every v2 table keeps its rows; the only new table is the
        // (empty) dismissal tombstone.
        let after = table_counts(&conn);
        for (name, count) in &before {
            assert!(
                after.contains(&(name.clone(), *count)),
                "table {name} lost rows: before {before:?}, after {after:?}"
            );
        }
        assert!(after.contains(&("continue_watching_dismissals".to_owned(), 0)));
        assert_eq!(after.len(), before.len() + 1);

        // Spot-check values, including the v2 manifest_json column.
        let (title, manifest): (String, String) = conn
            .query_row(
                "SELECT (SELECT title FROM media_items WHERE external_id = 'tt0133093'), \
                        (SELECT manifest_json FROM installed_extensions \
                         WHERE id = 'org.example.addon')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(title, "The Matrix");
        assert_eq!(manifest, r#"{"id":"org.example.addon"}"#);
        let position: f64 = conn
            .query_row(
                "SELECT position_secs FROM playback_progress \
                 WHERE external_id = 'tt0133093'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(position, 1800.0);

        // v3 index set: covering indexes in, unused/old ones out.
        let indexes = index_names(&conn);
        for expected in [
            "idx_playback_progress_cw",
            "idx_favorites_profile_time",
            "idx_collection_items_order",
            "idx_collections_profile",
            "idx_cached_metadata_expiry",
            "idx_watch_history_profile_time",
        ] {
            assert!(indexes.iter().any(|name| name == expected), "{indexes:?}");
        }
        for dropped in [
            "idx_media_items_kind",
            "idx_media_items_title",
            "idx_playback_progress_profile_time",
        ] {
            assert!(!indexes.iter().any(|name| name == dropped), "{indexes:?}");
        }
    }

    #[test]
    fn migrate_to_current_is_idempotent() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply_up_to(&mut conn, 2);
        seed_v2(&conn);
        migrate(&mut conn).unwrap();
        let counts = table_counts(&conn);
        let indexes = index_names(&conn);

        migrate(&mut conn).unwrap();
        migrate(&mut conn).unwrap();

        assert_eq!(schema_version(&conn).unwrap(), CURRENT_VERSION);
        assert_eq!(table_counts(&conn), counts);
        assert_eq!(index_names(&conn), indexes);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lighthouse-db-migrations-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn backup_files(dir: &std::path::Path) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().ends_with(".bak"))
            })
            .collect();
        files.sort();
        files
    }

    #[test]
    fn migrating_file_db_writes_pre_migration_backup() {
        let dir = temp_dir("backup");
        let path = dir.join("cinema.db");
        {
            let mut conn = Connection::open(&path).unwrap();
            apply_up_to(&mut conn, 2);
            seed_v2(&conn);
        }

        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), CURRENT_VERSION);
        assert_eq!(db.list_profiles().unwrap().len(), 1);
        drop(db);

        let backups = backup_files(&dir);
        assert_eq!(backups.len(), 1, "expected one snapshot in {dir:?}");
        let name = backups[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            name.starts_with("cinema.db.pre-v2-to-v7-"),
            "unexpected backup name: {name}"
        );
        // The snapshot is the pre-migration database: v2, rows intact,
        // no dismissal table yet.
        let snapshot = Connection::open(&backups[0]).unwrap();
        assert_eq!(schema_version(&snapshot).unwrap(), 2);
        let profiles: i64 = snapshot
            .query_row("SELECT COUNT(*) FROM profiles", [], |row| row.get(0))
            .unwrap();
        assert_eq!(profiles, 1);
        let dismissals: i64 = snapshot
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name = 'continue_watching_dismissals'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(dismissals, 0);
        drop(snapshot);

        // Reopening an up-to-date database writes no further snapshot.
        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), CURRENT_VERSION);
        drop(db);
        assert_eq!(backup_files(&dir).len(), 1);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fresh_and_in_memory_databases_skip_backup() {
        // In-memory: no path, no snapshot.
        let mut conn = Connection::open_in_memory().unwrap();
        apply_up_to(&mut conn, 2);
        seed_v2(&conn);
        assert_eq!(backup_before_migration(&conn, 2).unwrap(), None);
        migrate(&mut conn).unwrap();
        assert_eq!(schema_version(&conn).unwrap(), CURRENT_VERSION);

        // Fresh file database (version 0): nothing to lose, no snapshot.
        let dir = temp_dir("fresh");
        let path = dir.join("cinema.db");
        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), CURRENT_VERSION);
        drop(db);
        assert!(backup_files(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn migrate_v3_to_current_preserves_rows_and_writes_backup() {
        // In-memory: rows preserved, only the new (empty) table added.
        let mut conn = Connection::open_in_memory().unwrap();
        apply_up_to(&mut conn, 3);
        seed_v2(&conn);
        conn.execute(
            "INSERT INTO continue_watching_dismissals VALUES \
             (?1, 'imdb', 'tt0133093', '', 1800, 1700000800)",
            [PROFILE_ID],
        )
        .unwrap();
        let before = table_counts(&conn);
        assert_eq!(schema_version(&conn).unwrap(), 3);

        migrate(&mut conn).unwrap();

        assert_eq!(schema_version(&conn).unwrap(), CURRENT_VERSION);
        let after = table_counts(&conn);
        for (name, count) in &before {
            assert!(
                after.contains(&(name.clone(), *count)),
                "table {name} lost rows: before {before:?}, after {after:?}"
            );
        }
        assert!(after.contains(&("smart_collections".to_owned(), 0)));
        assert!(after.contains(&("subtitle_sync_prefs".to_owned(), 0)));
        assert!(after.contains(&("media_provenance".to_owned(), 0)));
        assert!(after.contains(&("extension_health".to_owned(), 0)));
        assert_eq!(after.len(), before.len() + 4);
        assert!(index_names(&conn)
            .iter()
            .any(|name| name == "idx_smart_collections_profile"));
        drop(conn);

        // File database: the generic pre-migration backup is written
        // before migrating, and holds the v3 database intact.
        let dir = temp_dir("v3-to-current");
        let path = dir.join("cinema.db");
        {
            let mut conn = Connection::open(&path).unwrap();
            apply_up_to(&mut conn, 3);
            seed_v2(&conn);
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), CURRENT_VERSION);
        assert_eq!(db.list_profiles().unwrap().len(), 1);
        assert!(db
            .list_smart_collections(uuid::Uuid::parse_str(PROFILE_ID).unwrap())
            .unwrap()
            .is_empty());
        drop(db);

        let backups = backup_files(&dir);
        assert_eq!(backups.len(), 1, "expected one snapshot in {dir:?}");
        let name = backups[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            name.starts_with("cinema.db.pre-v3-to-v7-"),
            "unexpected backup name: {name}"
        );
        let snapshot = Connection::open(&backups[0]).unwrap();
        assert_eq!(schema_version(&snapshot).unwrap(), 3);
        let smart_tables: i64 = snapshot
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name = 'smart_collections'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(smart_tables, 0);
        let profiles: i64 = snapshot
            .query_row("SELECT COUNT(*) FROM profiles", [], |row| row.get(0))
            .unwrap();
        assert_eq!(profiles, 1);
        drop(snapshot);

        // Reopening at current writes no further snapshot.
        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), CURRENT_VERSION);
        drop(db);
        assert_eq!(backup_files(&dir).len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migrate_v4_to_v5_subtitle_sync_preserves_rows_and_writes_backup() {
        // In-memory: rows preserved, only the new (empty) table.
        let mut conn = Connection::open_in_memory().unwrap();
        apply_up_to(&mut conn, 4);
        seed_v2(&conn);
        let before = table_counts(&conn);
        assert_eq!(schema_version(&conn).unwrap(), 4);

        apply_up_to(&mut conn, 5);

        assert_eq!(schema_version(&conn).unwrap(), 5);
        let after = table_counts(&conn);
        for (name, count) in &before {
            assert!(
                after.contains(&(name.clone(), *count)),
                "table {name} lost rows: before {before:?}, after {after:?}"
            );
        }
        assert!(after.contains(&("subtitle_sync_prefs".to_owned(), 0)));
        assert_eq!(after.len(), before.len() + 1);
        drop(conn);

        // File database: pre-migration backup snapshot (the
        // established pattern) holds the v4 database intact —
        // no subtitle table yet, rows present — and is the
        // rollback path.
        let dir = temp_dir("v4-to-v5");
        let path = dir.join("cinema.db");
        {
            let mut conn = Connection::open(&path).unwrap();
            apply_up_to(&mut conn, 4);
            seed_v2(&conn);
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), CURRENT_VERSION);
        assert_eq!(db.list_profiles().unwrap().len(), 1);
        drop(db);

        let backups = backup_files(&dir);
        assert_eq!(backups.len(), 1, "expected one snapshot in {dir:?}");
        let name = backups[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            name.starts_with("cinema.db.pre-v4-to-v7-"),
            "unexpected backup name: {name}"
        );
        let snapshot = Connection::open(&backups[0]).unwrap();
        assert_eq!(schema_version(&snapshot).unwrap(), 4);
        let subtitle_tables: i64 = snapshot
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name = 'subtitle_sync_prefs'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(subtitle_tables, 0);
        let profiles: i64 = snapshot
            .query_row("SELECT COUNT(*) FROM profiles", [], |row| row.get(0))
            .unwrap();
        assert_eq!(profiles, 1);
        drop(snapshot);

        // Reopening at current writes no further snapshot.
        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), CURRENT_VERSION);
        drop(db);
        assert_eq!(backup_files(&dir).len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn concurrent_opens_racing_migration_both_succeed() {
        // DB-1: two openers on a v4 file (double launch on upgrade
        // day) must serialize, not fail the loser with
        // "table subtitle_sync_prefs already exists".
        for trial in 0..8 {
            let dir = temp_dir(&format!("race-{trial}"));
            let path = dir.join("cinema.db");
            {
                let mut conn = Connection::open(&path).unwrap();
                apply_up_to(&mut conn, 4);
                seed_v2(&conn);
            }
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let path = path.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        Database::open(&path).map(|db| {
                            (
                                db.schema_version().unwrap(),
                                db.list_profiles().unwrap().len(),
                            )
                        })
                    })
                })
                .collect();
            for handle in handles {
                let (version, profiles) = handle
                    .join()
                    .unwrap()
                    .unwrap_or_else(|err| panic!("trial {trial}: racing open failed: {err}"));
                assert_eq!(version, CURRENT_VERSION);
                assert_eq!(profiles, 1);
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn stub_schema_with_right_table_names_is_rejected() {
        // DB-2: right names + user_version is not a Cinema database.
        let dir = temp_dir("stub");
        let path = dir.join("cinema.db");
        {
            let conn = Connection::open(&path).unwrap();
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
                "media_provenance",
            ] {
                conn.execute_batch(&format!("CREATE TABLE {table} (x)"))
                    .unwrap();
            }
            conn.execute_batch("PRAGMA user_version = 6").unwrap();
        }
        assert!(Database::open(&path).is_err(), "stub schema must not open");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dropped_index_or_missing_fk_is_rejected_by_verify() {
        // DB-2 variants: silent index loss and a favorites table
        // recreated without PK/FK must not verify as healthy.
        let mut db = Database::open_in_memory().unwrap();
        db.connection_mut()
            .execute_batch("DROP INDEX idx_playback_progress_cw")
            .unwrap();
        assert!(
            db.verify().is_err(),
            "dropped covering index must fail verify"
        );

        let mut db = Database::open_in_memory().unwrap();
        db.connection_mut()
            .execute_batch(
                "PRAGMA foreign_keys = OFF; DROP TABLE favorites; \
                 CREATE TABLE favorites (profile_id TEXT, provider TEXT, \
                 external_id TEXT, added_at INTEGER)",
            )
            .unwrap();
        assert!(
            db.verify().is_err(),
            "favorites without PK/FK must fail verify"
        );
    }

    #[test]
    fn foreign_trigger_view_and_table_are_rejected_by_verify() {
        // DB-3: no shipped migration creates triggers/views, and no
        // extra table is expected — any of them is foreign.
        let mut db = Database::open_in_memory().unwrap();
        db.connection_mut()
            .execute_batch(
                "CREATE TRIGGER evil AFTER INSERT ON profiles \
                 BEGIN DELETE FROM favorites; END; \
                 CREATE VIEW evil_view AS SELECT id FROM profiles; \
                 CREATE TABLE evil_table (x)",
            )
            .unwrap();
        assert!(db.verify().is_err(), "foreign objects must fail verify");
    }

    #[test]
    fn concurrent_fresh_opens_both_succeed() {
        // DB-1, fresh-file form: both racers read user_version 0.
        for trial in 0..4 {
            let dir = temp_dir(&format!("fresh-race-{trial}"));
            let path = dir.join("cinema.db");
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let path = path.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        Database::open(&path).map(|db| db.schema_version().unwrap())
                    })
                })
                .collect();
            for handle in handles {
                assert_eq!(handle.join().unwrap().unwrap(), CURRENT_VERSION);
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn populated_v0_with_known_shape_is_adopted_and_snapshotted() {
        // DB-6: user_version zeroed (partial restore / header
        // damage) over intact data must not brick the database
        // with a raw CREATE TABLE dump and no snapshot.
        for (tag, shape_version) in [("v0-adopt-v5", 5), ("v0-adopt-v2", 2)] {
            let dir = temp_dir(tag);
            let path = dir.join("cinema.db");
            {
                let mut conn = Connection::open(&path).unwrap();
                apply_up_to(&mut conn, shape_version);
                seed_v2(&conn);
                conn.execute_batch("PRAGMA user_version = 0").unwrap();
            }
            let db = Database::open(&path)
                .unwrap_or_else(|err| panic!("{tag}: populated v0 must open: {err}"));
            assert_eq!(db.schema_version().unwrap(), CURRENT_VERSION);
            assert_eq!(db.list_profiles().unwrap().len(), 1, "{tag}: data kept");
            drop(db);
            let backups = backup_files(&dir);
            assert_eq!(backups.len(), 1, "{tag}: snapshot before adopting");
            assert!(
                backups[0]
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .contains(".pre-v0-to-v7-"),
                "{tag}: {:?}",
                backups[0]
            );
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn populated_v0_with_unknown_shape_fails_typed_with_snapshot() {
        // DB-6: unknown populated v0 -> typed InvalidData (no raw
        // schema SQL in the message), snapshot taken first, data
        // left intact on disk.
        let dir = temp_dir("v0-unknown");
        let path = dir.join("cinema.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE profiles (x); INSERT INTO profiles VALUES ('keep-me')",
            )
            .unwrap();
        }
        let err = match Database::open(&path) {
            Ok(_) => panic!("unknown populated v0 must not open"),
            Err(err) => err,
        };
        assert!(
            matches!(err, DbError::InvalidData(_)),
            "expected typed InvalidData, got {err:?}"
        );
        assert!(
            !err.to_string().contains("CREATE TABLE"),
            "error must not dump schema SQL: {err}"
        );
        assert_eq!(backup_files(&dir).len(), 1, "snapshot before failing");
        let conn = Connection::open(&path).unwrap();
        let kept: String = conn
            .query_row("SELECT x FROM profiles", [], |row| row.get(0))
            .unwrap();
        assert_eq!(kept, "keep-me");
        drop(conn);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn failed_migration_retries_do_not_accumulate_snapshots_forever() {
        // DB-7: every launch retrying a deterministically failing
        // migration must not leave another full-size snapshot.
        let dir = temp_dir("migfail-cap");
        let path = dir.join("cinema.db");
        {
            let mut conn = Connection::open(&path).unwrap();
            apply_up_to(&mut conn, 2);
            seed_v2(&conn);
            // V3 drops this index; without it migration fails
            // deterministically on every attempt.
            conn.execute_batch("DROP INDEX idx_media_items_kind")
                .unwrap();
        }
        for attempt in 0..4 {
            assert!(
                Database::open(&path).is_err(),
                "attempt {attempt} must fail"
            );
        }
        let backups = backup_files(&dir);
        assert!(
            !backups.is_empty() && backups.len() <= 2,
            "snapshots must be capped, found {}: {backups:?}",
            backups.len()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migrate_v5_to_v6_provenance_preserves_rows_and_is_idempotent() {
        // In-memory: every v5 row survives; the only addition is
        // the empty provenance table plus its indexes.
        let mut conn = Connection::open_in_memory().unwrap();
        apply_up_to(&mut conn, 5);
        seed_v2(&conn);
        let before = table_counts(&conn);
        assert_eq!(schema_version(&conn).unwrap(), 5);

        migrate_to(&mut conn, 6).unwrap();

        assert_eq!(schema_version(&conn).unwrap(), 6);
        let after = table_counts(&conn);
        for (name, count) in &before {
            assert!(
                after.contains(&(name.clone(), *count)),
                "table {name} lost rows: before {before:?}, after {after:?}"
            );
        }
        assert!(after.contains(&("media_provenance".to_owned(), 0)));
        assert_eq!(after.len(), before.len() + 1);
        let indexes = index_names(&conn);
        for expected in [
            "idx_media_provenance_addon",
            "idx_media_provenance_one_locked",
            "idx_media_provenance_source_updated",
        ] {
            assert!(indexes.iter().any(|name| name == expected), "{indexes:?}");
        }
        verify_schema(&conn, 6).unwrap();

        // Alternate sources for one title coexist (attribution is
        // not last-writer-wins); exactly one may be locked.
        conn.execute_batch(
            "INSERT INTO media_provenance VALUES \
                 ('imdb', 'tt0133093', 'org.example.addon', 'addon_meta', 1, 1700001000), \
                 ('imdb', 'tt0133093', 'org.other.addon', 'addon_catalog', 0, 1700001100), \
                 ('imdb', 'tt0903747', '', 'manual', 1, 1700001200)",
        )
        .unwrap();

        // Re-running migrate to v6 is a no-op: provenance
        // rows, counts, and indexes are untouched.
        migrate_to(&mut conn, 6).unwrap();
        migrate_to(&mut conn, 6).unwrap();
        assert_eq!(schema_version(&conn).unwrap(), 6);
        let provenance: i64 = conn
            .query_row("SELECT COUNT(*) FROM media_provenance", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(provenance, 3);
        assert_eq!(index_names(&conn), indexes);
        drop(conn);

        // File database: the pre-migration snapshot holds the v5
        // database intact (no provenance table yet) as the
        // rollback path; reopening at current writes no new snapshot.
        let dir = temp_dir("v5-to-v6");
        let path = dir.join("cinema.db");
        {
            let mut conn = Connection::open(&path).unwrap();
            apply_up_to(&mut conn, 5);
            seed_v2(&conn);
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), CURRENT_VERSION);
        assert_eq!(db.list_profiles().unwrap().len(), 1);
        drop(db);

        let backups = backup_files(&dir);
        assert_eq!(backups.len(), 1, "expected one snapshot in {dir:?}");
        let name = backups[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            name.starts_with("cinema.db.pre-v5-to-v7-"),
            "unexpected backup name: {name}"
        );
        let snapshot = Connection::open(&backups[0]).unwrap();
        assert_eq!(schema_version(&snapshot).unwrap(), 5);
        let provenance_tables: i64 = snapshot
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name = 'media_provenance'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(provenance_tables, 0);
        let media: i64 = snapshot
            .query_row("SELECT COUNT(*) FROM media_items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(media, 2);
        drop(snapshot);

        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), CURRENT_VERSION);
        drop(db);
        assert_eq!(backup_files(&dir).len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migrate_v6_to_v7_extension_health_preserves_rows_and_is_idempotent() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply_up_to(&mut conn, 6);
        seed_v2(&conn);
        let before = table_counts(&conn);
        assert_eq!(schema_version(&conn).unwrap(), 6);

        migrate(&mut conn).unwrap();

        assert_eq!(schema_version(&conn).unwrap(), 7);
        assert_eq!(CURRENT_VERSION, 7);
        let after = table_counts(&conn);
        for (name, count) in &before {
            assert!(
                after.contains(&(name.clone(), *count)),
                "table {name} lost rows: before {before:?}, after {after:?}"
            );
        }
        assert!(after.contains(&("extension_health".to_owned(), 0)));
        assert_eq!(after.len(), before.len() + 1);
        verify_schema(&conn, 7).unwrap();

        // Health rows belong to an installed extension and cascade
        // away with it; the error-kind CHECK refuses free text.
        conn.execute_batch(
            "INSERT INTO extension_health VALUES \
                 ('org.example.addon', 1700002000, NULL, 1700002000, 2, 'timeout')",
        )
        .unwrap();
        assert!(conn
            .execute(
                "INSERT INTO extension_health VALUES \
                     ('org.example.addon', 1, NULL, 1, 1, 'https://x/SECRET') \
                 ON CONFLICT (extension_id) DO UPDATE SET \
                     last_error_kind = excluded.last_error_kind",
                [],
            )
            .is_err());
        migrate(&mut conn).unwrap();
        let failures: i64 = conn
            .query_row(
                "SELECT consecutive_failures FROM extension_health",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(failures, 2, "re-migrate is a no-op");
        conn.execute(
            "DELETE FROM installed_extensions WHERE id = 'org.example.addon'",
            [],
        )
        .unwrap();
        let health_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM extension_health", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(health_rows, 0, "health cascades on uninstall");
    }

    #[test]
    fn provenance_constraints_and_lifecycle() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply_up_to(&mut conn, 5);
        seed_v2(&conn);
        migrate(&mut conn).unwrap();

        let insert = |conn: &Connection,
                      provider: &str,
                      external_id: &str,
                      addon_id: &str,
                      source_kind: &str,
                      locked: i64| {
            conn.execute(
                "INSERT INTO media_provenance VALUES (?1, ?2, ?3, ?4, ?5, 1700001000)",
                rusqlite::params![provider, external_id, addon_id, source_kind, locked],
            )
        };

        insert(
            &conn,
            "imdb",
            "tt0133093",
            "org.example.addon",
            "addon_meta",
            1,
        )
        .unwrap();
        // Same source recorded twice is one row, not two.
        assert!(
            insert(
                &conn,
                "imdb",
                "tt0133093",
                "org.example.addon",
                "addon_meta",
                0
            )
            .is_err(),
            "duplicate provenance PK must be rejected"
        );
        // A second locked source for the same title would make
        // "the locked override" ambiguous.
        assert!(
            insert(
                &conn,
                "imdb",
                "tt0133093",
                "org.other.addon",
                "addon_meta",
                1
            )
            .is_err(),
            "second locked provenance row must be rejected"
        );
        insert(
            &conn,
            "imdb",
            "tt0133093",
            "org.other.addon",
            "addon_catalog",
            0,
        )
        .unwrap();
        // Addon sources must name the addon; non-addon sources
        // must not invent one ('' is the no-addon sentinel).
        assert!(insert(&conn, "imdb", "tt0903747", "", "addon_meta", 0).is_err());
        assert!(insert(&conn, "imdb", "tt0903747", "org.example.addon", "manual", 0).is_err());
        assert!(insert(&conn, "imdb", "tt0903747", "", "local_library", 0).is_ok());
        // Unknown source kinds and non-boolean locked flags are
        // rejected at the schema, not just by callers.
        assert!(insert(&conn, "imdb", "tt0903747", "", "scraped", 0).is_err());
        assert!(insert(&conn, "imdb", "tt0903747", "", "manual", 2).is_err());
        // Provenance cannot point at a media row that does not exist.
        assert!(
            insert(
                &conn,
                "imdb",
                "tt0000000",
                "org.example.addon",
                "addon_meta",
                0
            )
            .is_err(),
            "provenance for missing media must be rejected"
        );

        // Uninstalling the addon must not erase attribution: the
        // row stays so the orphaned source can still be named
        // and selectively purged later (challenge P-8). There is
        // deliberately no FK to installed_extensions.
        conn.execute(
            "DELETE FROM installed_extensions WHERE id = 'org.example.addon'",
            [],
        )
        .unwrap();
        let surviving: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM media_provenance \
                 WHERE addon_id = 'org.example.addon'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(surviving, 1);

        // Deleting the media item cascades its provenance, like
        // every other per-media table; the other title's rows stay.
        conn.execute(
            "DELETE FROM media_items WHERE external_id = 'tt0133093'",
            [],
        )
        .unwrap();
        let remaining: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT external_id FROM media_provenance ORDER BY external_id")
                .unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .map(|row| row.unwrap())
                .collect()
        };
        assert_eq!(remaining, ["tt0903747"]);
    }
}
