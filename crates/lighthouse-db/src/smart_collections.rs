//! Smart collections (schema v4): CRUD over `smart_collections`
//! plus read-time evaluation against the owning profile's library.
//!
//! Membership is never materialized. Evaluation assembles
//! [`SmartCandidate`] facts from the profile's library union —
//! favorites, manual collection items, playback progress, watch
//! history, downloads — and runs the pure rule evaluation in
//! `lighthouse_core::smart`. It is deliberately in-Rust rather than
//! compiled SQL: the candidate set is library-scale, the finished
//! clamp stays single-sourced in core (no second SQL copy to
//! drift), and genre matching reads the already-parsed
//! `genres_json`. Nothing here calls an addon or catalog: a smart
//! collection can only surface titles already in the local library,
//! so rules and viewing state never leave the device.
//!
//! Stored rules fail closed: unparseable JSON, an unknown rule
//! type, or a future `version` is an [`DbError::InvalidData`] on
//! read, never a partially evaluated collection. Listing is the
//! one exception: a single unreadable row (e.g. written by a newer
//! build) is skipped and logged so the rest stay visible, and is
//! reported by `unreadable_smart_collections` so it stays
//! deletable by id instead of poisoning the whole list.
//!
//! Writes enforce the invariants `lighthouse_core::collections`
//! declares: canonical names (trimmed, whitespace-collapsed,
//! length-capped, no control or bidi override/isolate characters;
//! legitimate ZWNJ/ZWJ and bidi marks kept),
//! uniqueness per profile across manual **and** smart collections
//! case-insensitively, duplicate-free non-contradictory rule sets,
//! and a per-profile cap. Violations are typed
//! [`DbError::Validation`] errors, never raw SQLite constraint
//! text. There are no reserved names: preset labels such as
//! "Favorites" are ordinary saveable names.

use std::collections::{HashMap, HashSet};

use lighthouse_core::{
    ensure_name_available, evaluate_smart_rules, is_finished, normalize_collection_name,
    validate_smart_rules_strict, CollectionError, MediaItem, SmartCandidate, SmartCollectionRules,
    SmartRule, ValidationError, MAX_EXPORT_COLLECTIONS,
};
use rusqlite::{params, OptionalExtension};
use uuid::Uuid;

use crate::models::SmartCollection;
use crate::repositories::{media_from_row, parse_uuid};
use crate::{Database, DbError, Result};

/// Candidate universe: the profile's library union (module docs),
/// full media rows in deterministic title order. `media_items`
/// alone is *not* the universe — it accumulates browsed catalog
/// entries that were never in the library. Parameter: profile id.
const LIBRARY_ITEMS_SQL: &str = "\
    WITH library AS ( \
        SELECT provider, external_id FROM favorites WHERE profile_id = ?1 \
        UNION \
        SELECT ci.provider, ci.external_id FROM collection_items ci \
        JOIN collections c ON c.id = ci.collection_id \
        WHERE c.profile_id = ?1 \
        UNION \
        SELECT provider, external_id FROM playback_progress \
        WHERE profile_id = ?1 \
        UNION \
        SELECT provider, external_id FROM watch_history \
        WHERE profile_id = ?1 \
        UNION \
        SELECT provider, external_id FROM downloads WHERE profile_id = ?1 \
    ) \
    SELECT m.provider, m.external_id, m.kind, m.title, m.year, \
           m.genres_json, m.poster_url, m.backdrop_url, \
           m.description, m.rating \
    FROM library l \
    JOIN media_items m \
      ON m.provider = l.provider AND m.external_id = l.external_id \
    ORDER BY m.title COLLATE NOCASE, m.provider, m.external_id";

/// Most smart collections one profile may hold. Aligned with the
/// export bound: a profile past this could not be exported whole,
/// and an unbounded list is render cost with no user value.
const MAX_SMART_COLLECTIONS_PER_PROFILE: usize = MAX_EXPORT_COLLECTIONS;

/// Stored `rules_json` larger than this is rejected before serde
/// builds the value: a legitimate set (≤16 rules, genre labels
/// ≤64 chars) serializes to a few KiB, so this is generous while
/// still bounding corrupt/imported rows.
const MAX_STORED_RULES_JSON_BYTES: usize = 64 * 1024;

/// Maps a core collection-invariant failure onto the typed DB
/// validation error, preserving the human-readable reason (the
/// app surfaces `Display` in its status banner).
fn collection_error(err: CollectionError) -> DbError {
    match err {
        CollectionError::Validation(err) => err.into(),
        CollectionError::NameTaken { name } => ValidationError::OutOfRange {
            field: "collection name",
            value: format!("{name:?} already exists in this profile"),
        }
        .into(),
        CollectionError::ContradictoryRules(reason) => ValidationError::OutOfRange {
            field: "smart collection rules",
            value: reason,
        }
        .into(),
        other => ValidationError::OutOfRange {
            field: "smart collection",
            value: other.to_string(),
        }
        .into(),
    }
}

fn name_taken(name: &str) -> DbError {
    collection_error(CollectionError::NameTaken {
        name: name.to_owned(),
    })
}

/// Backstop for the check-then-write name check: if another
/// connection wins the race, the UNIQUE constraint still surfaces
/// as the typed name-taken error, not raw SQLite text.
fn map_write_error(err: rusqlite::Error, canonical_name: &str) -> DbError {
    if let rusqlite::Error::SqliteFailure(failure, _) = &err {
        if failure.code == rusqlite::ErrorCode::ConstraintViolation {
            return name_taken(canonical_name);
        }
    }
    err.into()
}

/// Bidi embeddings/overrides and isolates can make a stored name
/// render as a different name in every list, and the purely
/// invisible ZWSP/BOM make distinct names look identical; reject
/// them here on the write path. The set matches core exactly
/// (I-10): ZWNJ/ZWJ, the bidi marks ALM/LRM/RLM, and the word
/// joiner are legitimate, meaning-bearing text and pass verbatim.
fn reject_bidi_formatting(name: &str) -> Result<()> {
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

/// Canonicalizes and strict-validates a proposed write: canonical
/// name (availability is checked against the DB by the caller),
/// genre labels trimmed, rule set duplicate-free and, under
/// `All`, non-contradictory. Returns the name, the rules as they
/// will be stored, and their JSON.
fn prepare_write(
    name: &str,
    rules: &SmartCollectionRules,
) -> Result<(String, SmartCollectionRules, String)> {
    reject_bidi_formatting(name)?;
    let canonical_name = normalize_collection_name(name)?;
    let mut rules = rules.clone();
    for rule in &mut rules.rules {
        if let SmartRule::Genre { genre, .. } = rule {
            *genre = genre.trim().to_owned();
        }
    }
    validate_smart_rules_strict(&rules).map_err(collection_error)?;
    // Strict duplicate detection compares genre labels ASCII-only
    // and kind sets order-sensitively; evaluation is Unicode
    // case-insensitive and set-based, so close those two gaps
    // here (e.g. Genre CAFÉ + Genre café is one claim twice).
    for (index, rule) in rules.rules.iter().enumerate() {
        let duplicate = rules.rules[..index]
            .iter()
            .any(|earlier| match (earlier, rule) {
                (
                    SmartRule::Genre {
                        genre: a,
                        negated: na,
                    },
                    SmartRule::Genre {
                        genre: b,
                        negated: nb,
                    },
                ) => na == nb && a.to_lowercase() == b.to_lowercase(),
                (SmartRule::Kind { kinds: a }, SmartRule::Kind { kinds: b }) => {
                    a.len() == b.len() && a.iter().all(|kind| b.contains(kind))
                }
                _ => false,
            });
        if duplicate {
            return Err(ValidationError::OutOfRange {
                field: "smart collection rules",
                value: format!("duplicate rule: {rule:?}"),
            }
            .into());
        }
    }
    let rules_json = serde_json::to_string(&rules)?;
    Ok((canonical_name, rules, rules_json))
}

/// Parses stored rules, failing closed (module docs).
fn parse_stored_rules(id: Uuid, rules_json: &str) -> Result<SmartCollectionRules> {
    if rules_json.len() > MAX_STORED_RULES_JSON_BYTES {
        return Err(DbError::InvalidData(format!(
            "smart collection {id} has oversized stored rules \
             ({} bytes, max {MAX_STORED_RULES_JSON_BYTES})",
            rules_json.len()
        )));
    }
    let rules: SmartCollectionRules = serde_json::from_str(rules_json).map_err(|err| {
        DbError::InvalidData(format!(
            "smart collection {id} has unreadable rules (needs a newer \
             version of Lighthouse?): {err}"
        ))
    })?;
    rules.validate().map_err(|err| {
        DbError::InvalidData(format!(
            "smart collection {id} has invalid rules (needs a newer \
             version of Lighthouse?): {err}"
        ))
    })?;
    Ok(rules)
}

type SmartRow = (String, String, String, i64, i64);

/// Readable collections plus unreadable `(id, stored name)` rows.
type SmartScan = (Vec<SmartCollection>, Vec<(Uuid, String)>);

fn smart_from_row(id: Uuid, row: SmartRow) -> Result<SmartCollection> {
    let (profile_id, name, rules_json, created_at, updated_at) = row;
    Ok(SmartCollection {
        id,
        profile_id: parse_uuid(&profile_id)?,
        name,
        rules: parse_stored_rules(id, &rules_json)?,
        created_at,
        updated_at,
    })
}

impl Database {
    // ---- Smart collections ------------------------------------------------

    /// Every collection name in a profile, manual and smart
    /// together (the uniqueness universe), optionally excluding
    /// one smart collection (the one being renamed, so re-casing
    /// its own name is not a conflict — but a legacy manual
    /// collection sharing the name still is). Non-text stored
    /// names are corrupt rows: skipped and logged, as in lists.
    fn collection_names(
        &self,
        profile_id: Uuid,
        excluding_smart_id: Option<Uuid>,
    ) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT name FROM collections WHERE profile_id = ?1 \
             UNION ALL \
             SELECT name FROM smart_collections \
             WHERE profile_id = ?1 AND id <> ?2",
        )?;
        let excluding = excluding_smart_id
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

    /// Creates a smart collection for a profile and returns it as
    /// stored (fresh id, `created_at == updated_at == now`, name
    /// and genre labels canonicalized). Enforces the declared
    /// invariants (module docs): canonical name unique across
    /// manual and smart collections case-insensitively,
    /// duplicate-free non-contradictory rules, per-profile cap,
    /// existing profile — all as typed [`DbError::Validation`].
    /// The checks and the insert run in one immediate
    /// transaction, so they cannot race another writer.
    pub fn create_smart_collection(
        &self,
        profile_id: Uuid,
        name: &str,
        rules: &SmartCollectionRules,
        now: i64,
    ) -> Result<SmartCollection> {
        let (candidate, rules, rules_json) = prepare_write(name, rules)?;
        self.transaction(|db| {
            let profile_exists: bool = db.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM profiles WHERE id = ?1)",
                params![profile_id.to_string()],
                |row| row.get(0),
            )?;
            if !profile_exists {
                return Err(ValidationError::OutOfRange {
                    field: "profile",
                    value: format!("no such profile: {profile_id}"),
                }
                .into());
            }
            let count: i64 = db.conn.query_row(
                "SELECT COUNT(*) FROM smart_collections WHERE profile_id = ?1",
                params![profile_id.to_string()],
                |row| row.get(0),
            )?;
            if count >= MAX_SMART_COLLECTIONS_PER_PROFILE as i64 {
                return Err(ValidationError::OutOfRange {
                    field: "smart collections",
                    value: format!(
                        "profile already has the maximum of \
                         {MAX_SMART_COLLECTIONS_PER_PROFILE} smart collections"
                    ),
                }
                .into());
            }
            let existing = db.collection_names(profile_id, None)?;
            let canonical =
                ensure_name_available(existing.iter().map(String::as_str), &candidate, None)
                    .map_err(collection_error)?;
            let collection = SmartCollection {
                id: Uuid::new_v4(),
                profile_id,
                name: canonical,
                rules,
                created_at: now,
                updated_at: now,
            };
            db.conn
                .execute(
                    "INSERT INTO smart_collections \
                         (id, profile_id, name, rules_json, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![
                        collection.id.to_string(),
                        profile_id.to_string(),
                        collection.name,
                        rules_json,
                        now,
                    ],
                )
                .map_err(|err| map_write_error(err, &collection.name))?;
            Ok(collection)
        })
    }

    /// Fetches one smart collection by id. Fails closed
    /// ([`DbError::InvalidData`]) if its stored rules cannot be
    /// understood by this build.
    pub fn get_smart_collection(&self, id: Uuid) -> Result<Option<SmartCollection>> {
        let row = self
            .conn
            .query_row(
                "SELECT profile_id, name, rules_json, created_at, updated_at \
                 FROM smart_collections WHERE id = ?1",
                params![id.to_string()],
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
            .optional()?;
        row.map(|row| smart_from_row(id, row)).transpose()
    }

    /// Scans a profile's smart rows once, splitting readable
    /// collections from unreadable ones (id + stored name, for a
    /// banner/delete affordance). Unreadable rows — future rule
    /// version, corrupt JSON, wrong column types — are isolated
    /// per row and logged, never fatal to the scan. A row whose
    /// id is not a UUID cannot be addressed by the id-based APIs,
    /// so it is only logged (with its raw id) and skipped.
    fn scan_smart_collections(&self, profile_id: Uuid) -> Result<SmartScan> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, rules_json, created_at, updated_at \
             FROM smart_collections WHERE profile_id = ?1 \
             ORDER BY created_at, name COLLATE NOCASE, id",
        )?;
        let mut rows = stmt.query(params![profile_id.to_string()])?;
        let mut collections = Vec::new();
        let mut unreadable = Vec::new();
        while let Some(row) = rows.next()? {
            let raw_id = row.get::<_, String>(0).unwrap_or_default();
            let id = match parse_uuid(&raw_id) {
                Ok(id) => id,
                Err(err) => {
                    tracing::warn!(
                        %err,
                        raw_id,
                        "skipping smart collection row with unreadable id"
                    );
                    continue;
                }
            };
            let parsed = (|| -> Result<SmartCollection> {
                Ok(SmartCollection {
                    id,
                    profile_id,
                    name: row.get(1)?,
                    rules: parse_stored_rules(id, &row.get::<_, String>(2)?)?,
                    created_at: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            })();
            match parsed {
                Ok(collection) => collections.push(collection),
                Err(err) => {
                    let name = row.get::<_, String>(1).unwrap_or_default();
                    tracing::warn!(
                        %err,
                        smart_collection_id = %id,
                        name,
                        "skipping unreadable smart collection row"
                    );
                    unreadable.push((id, name));
                }
            }
        }
        Ok((collections, unreadable))
    }

    /// Lists a profile's readable smart collections, oldest first
    /// (case-insensitive name tie-break). Unreadable rows are
    /// skipped and logged rather than failing the whole list —
    /// see [`unreadable_smart_collections`](
    /// Self::unreadable_smart_collections) and module docs.
    /// Legacy non-canonical names are returned as stored;
    /// normalization happens on the next write, not on read.
    pub fn list_smart_collections(&self, profile_id: Uuid) -> Result<Vec<SmartCollection>> {
        Ok(self.scan_smart_collections(profile_id)?.0)
    }

    /// The profile's smart collections this build cannot read
    /// (future rule version, corrupt stored data), as
    /// `(id, stored name)` in list order. They are absent from
    /// [`list_smart_collections`](Self::list_smart_collections);
    /// surface them by name and offer
    /// [`delete_smart_collection`](Self::delete_smart_collection)
    /// by id so a downgrade or corrupt row never strands them.
    pub fn unreadable_smart_collections(&self, profile_id: Uuid) -> Result<Vec<(Uuid, String)>> {
        Ok(self.scan_smart_collections(profile_id)?.1)
    }

    /// Renames a smart collection and/or replaces its rules,
    /// bumping `updated_at`. The owning profile never changes.
    /// Returns `true` if the collection existed. Enforces the
    /// same invariants as create (canonical name unique across
    /// both kinds, strict rules), excluding the collection
    /// itself from the name check. Updating a row whose stored
    /// rules are unreadable repairs it, since the old rules are
    /// never parsed here.
    pub fn update_smart_collection(
        &self,
        id: Uuid,
        name: &str,
        rules: &SmartCollectionRules,
        now: i64,
    ) -> Result<bool> {
        let (candidate, _rules, rules_json) = prepare_write(name, rules)?;
        self.transaction(|db| {
            let profile_id = db
                .conn
                .query_row(
                    "SELECT profile_id FROM smart_collections WHERE id = ?1",
                    params![id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            let Some(profile_id) = profile_id else {
                return Ok(false);
            };
            let profile_id = parse_uuid(&profile_id)?;
            let existing = db.collection_names(profile_id, Some(id))?;
            let canonical =
                ensure_name_available(existing.iter().map(String::as_str), &candidate, None)
                    .map_err(collection_error)?;
            let changed = db
                .conn
                .execute(
                    "UPDATE smart_collections \
                     SET name = ?2, rules_json = ?3, updated_at = ?4 \
                     WHERE id = ?1",
                    params![id.to_string(), canonical, rules_json, now],
                )
                .map_err(|err| map_write_error(err, &canonical))?;
            Ok(changed > 0)
        })
    }

    /// Deletes a smart collection (media items are kept; there is
    /// no stored membership to clean up). Returns `true` if it
    /// existed.
    pub fn delete_smart_collection(&self, id: Uuid) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM smart_collections WHERE id = ?1",
            params![id.to_string()],
        )?;
        Ok(changed > 0)
    }

    /// Evaluates a stored smart collection against its profile's
    /// library, in deterministic title order. `Ok(None)` when no
    /// such collection exists; fails closed on unreadable rules.
    pub fn evaluate_smart_collection(&self, id: Uuid) -> Result<Option<Vec<MediaItem>>> {
        let Some(collection) = self.get_smart_collection(id)? else {
            return Ok(None);
        };
        Ok(Some(self.evaluate_smart_collection_rules(
            collection.profile_id,
            &collection.rules,
        )?))
    }

    /// Evaluates an (unsaved) rule set against a profile's library
    /// — the builder-preview path; same universe and ordering as
    /// [`evaluate_smart_collection`](Self::evaluate_smart_collection).
    /// The rule set is validated first.
    pub fn evaluate_smart_collection_rules(
        &self,
        profile_id: Uuid,
        rules: &SmartCollectionRules,
    ) -> Result<Vec<MediaItem>> {
        rules.validate()?;
        let candidates = self.smart_candidates(profile_id)?;
        Ok(evaluate_smart_rules(rules, &candidates)
            .into_iter()
            .cloned()
            .collect())
    }

    /// Assembles the candidate facts for a profile's library union.
    /// Finished/unfinished are derived here with the core clamp
    /// over progress + history records (any record for the title:
    /// for a series, some episode — the Library filters' semantics).
    fn smart_candidates(&self, profile_id: Uuid) -> Result<Vec<SmartCandidate>> {
        let mut stmt = self.conn.prepare(LIBRARY_ITEMS_SQL)?;
        let mut rows = stmt.query(params![profile_id.to_string()])?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            // Corrupt-row isolation, as in the repository lists.
            match media_from_row(row, 0) {
                Ok(item) => items.push(item),
                Err(err) => tracing::warn!(%err, "skipping corrupt media row"),
            }
        }
        drop(rows);
        drop(stmt);

        let favorites: HashSet<(String, String)> = {
            let mut stmt = self
                .conn
                .prepare("SELECT provider, external_id FROM favorites WHERE profile_id = ?1")?;
            let mut rows = stmt.query(params![profile_id.to_string()])?;
            let mut set = HashSet::new();
            while let Some(row) = rows.next()? {
                // Corrupt-row isolation (DB-8).
                let parsed = (|| -> Result<(String, String)> { Ok((row.get(0)?, row.get(1)?)) })();
                match parsed {
                    Ok(key) => {
                        set.insert(key);
                    }
                    Err(err) => {
                        tracing::warn!(%err, "skipping corrupt favorite row")
                    }
                }
            }
            set
        };

        // (provider, external_id) -> (has_finished, has_unfinished)
        let mut watch_state: HashMap<(String, String), (bool, bool)> = HashMap::new();
        let mut stmt = self.conn.prepare(
            "SELECT provider, external_id, position_secs, duration_secs \
             FROM playback_progress WHERE profile_id = ?1 \
             UNION ALL \
             SELECT provider, external_id, position_secs, duration_secs \
             FROM watch_history WHERE profile_id = ?1",
        )?;
        let mut rows = stmt.query(params![profile_id.to_string()])?;
        while let Some(row) = rows.next()? {
            // Corrupt-row isolation (DB-8).
            let parsed = (|| -> Result<((String, String), f64, f64)> {
                Ok(((row.get(0)?, row.get(1)?), row.get(2)?, row.get(3)?))
            })();
            let (key, position_secs, duration_secs) = match parsed {
                Ok(entry) => entry,
                Err(err) => {
                    tracing::warn!(%err, "skipping corrupt progress row");
                    continue;
                }
            };
            let entry = watch_state.entry(key).or_default();
            if is_finished(position_secs, duration_secs) {
                entry.0 = true;
            } else if position_secs > 0.0 {
                entry.1 = true;
            }
        }
        drop(rows);
        drop(stmt);

        Ok(items
            .into_iter()
            .map(|item| {
                let key = (item.id.provider.clone(), item.id.external_id.clone());
                let (has_finished, has_unfinished) =
                    watch_state.get(&key).copied().unwrap_or_default();
                SmartCandidate {
                    is_favorite: favorites.contains(&key),
                    has_finished,
                    has_unfinished,
                    item,
                }
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use lighthouse_core::{
        Collection, MatchMode, MediaId, MediaKind, Profile, SmartRule, WatchProgress,
    };

    use super::*;

    const NOW: i64 = 1_700_000_000;

    fn item(
        external_id: &str,
        kind: MediaKind,
        title: &str,
        year: Option<u16>,
        rating: Option<f32>,
        genres: &[&str],
    ) -> MediaItem {
        let mut item = MediaItem::new(MediaId::imdb(external_id).unwrap(), kind, title);
        item.year = year;
        item.rating = rating;
        item.genres = genres.iter().map(|genre| (*genre).to_owned()).collect();
        item
    }

    fn titles(items: &[MediaItem]) -> Vec<&str> {
        items.iter().map(|item| item.title.as_str()).collect()
    }

    /// Library: a favorited finished 90s sci-fi film, an unfinished
    /// 90s sci-fi film (manual collection), an unwatched drama
    /// series (favorite), plus a browsed-only sci-fi film that is
    /// in `media_items` but in nobody's library.
    fn seeded_db() -> (Database, Profile) {
        let db = Database::open_in_memory().unwrap();
        let profile = Profile::new("Alex");
        db.create_profile(&profile, NOW).unwrap();

        let matrix = item(
            "tt0133093",
            MediaKind::Movie,
            "The Matrix",
            Some(1999),
            Some(8.7),
            &["Sci-Fi"],
        );
        let dark_city = item(
            "tt0118929",
            MediaKind::Movie,
            "Dark City",
            Some(1998),
            Some(7.6),
            &["Sci-Fi"],
        );
        let show = item(
            "tt0903747",
            MediaKind::Series,
            "Breaking Bad",
            Some(2008),
            Some(9.5),
            &["Drama"],
        );
        let browsed = item(
            "tt0000001",
            MediaKind::Movie,
            "Browsed Only",
            Some(1995),
            Some(9.9),
            &["Sci-Fi"],
        );
        for media in [&matrix, &dark_city, &show, &browsed] {
            db.upsert_media_item(media, NOW).unwrap();
        }
        db.add_favorite(profile.id, &matrix.id, NOW).unwrap();
        db.add_favorite(profile.id, &show.id, NOW).unwrap();
        let manual = Collection::new(profile.id, "Watchlist");
        db.create_collection(&manual, NOW).unwrap();
        db.add_collection_item(manual.id, &dark_city.id, NOW)
            .unwrap();
        // Matrix finished (history), Dark City started-unfinished
        // (progress), Breaking Bad untouched.
        db.record_watch_history(
            profile.id,
            &matrix.id,
            None,
            WatchProgress::new(8_160.0, 8_160.0).unwrap(),
            NOW,
        )
        .unwrap();
        db.save_playback_progress(
            profile.id,
            &dark_city.id,
            None,
            WatchProgress::new(1_800.0, 6_000.0).unwrap(),
            NOW,
        )
        .unwrap();
        (db, profile)
    }

    #[test]
    fn crud_round_trip_and_name_uniqueness() {
        let (db, profile) = seeded_db();
        let rules = SmartCollectionRules::new(
            MatchMode::All,
            vec![SmartRule::Genre {
                genre: "Sci-Fi".into(),
                negated: false,
            }],
        );
        let created = db
            .create_smart_collection(profile.id, "90s sci-fi", &rules, NOW)
            .unwrap();
        assert_eq!(created.created_at, NOW);
        assert_eq!(created.updated_at, NOW);
        assert_eq!(
            db.get_smart_collection(created.id).unwrap(),
            Some(created.clone())
        );
        assert_eq!(
            db.list_smart_collections(profile.id).unwrap(),
            vec![created.clone()]
        );

        // Same name again for this profile: unique constraint.
        assert!(db
            .create_smart_collection(profile.id, "90s sci-fi", &rules, NOW)
            .is_err());
        // Invalid rules / empty name are rejected before any write.
        let empty = SmartCollectionRules::new(MatchMode::All, vec![]);
        assert!(db
            .create_smart_collection(profile.id, "x", &empty, NOW)
            .is_err());
        assert!(db
            .create_smart_collection(profile.id, "  ", &rules, NOW)
            .is_err());

        // Update renames, replaces rules, bumps updated_at only.
        let new_rules =
            SmartCollectionRules::new(MatchMode::Any, vec![SmartRule::Favorite { value: true }]);
        assert!(db
            .update_smart_collection(created.id, "Favorites", &new_rules, NOW + 60)
            .unwrap());
        let fetched = db.get_smart_collection(created.id).unwrap().unwrap();
        assert_eq!(fetched.name, "Favorites");
        assert_eq!(fetched.rules, new_rules);
        assert_eq!(fetched.created_at, NOW);
        assert_eq!(fetched.updated_at, NOW + 60);
        assert!(!db
            .update_smart_collection(Uuid::new_v4(), "Nope", &new_rules, NOW)
            .unwrap());

        assert!(db.delete_smart_collection(created.id).unwrap());
        assert!(!db.delete_smart_collection(created.id).unwrap());
        assert_eq!(db.get_smart_collection(created.id).unwrap(), None);
        assert_eq!(db.evaluate_smart_collection(created.id).unwrap(), None);
    }

    #[test]
    fn evaluation_uses_library_union_and_profile_facts() {
        let (db, profile) = seeded_db();
        let eval = |rules: SmartCollectionRules| {
            titles(
                &db.evaluate_smart_collection_rules(profile.id, &rules)
                    .unwrap(),
            )
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
        };
        let all = |rules: Vec<SmartRule>| SmartCollectionRules::new(MatchMode::All, rules);

        // Genre over the library union: browsed-only title excluded
        // despite matching, title order deterministic.
        assert_eq!(
            eval(all(vec![SmartRule::Genre {
                genre: "sci-fi".into(),
                negated: false
            }])),
            ["Dark City", "The Matrix"]
        );
        // 90s sci-fi not finished: Dark City (unfinished counts as
        // not finished; finished=false is "no finished record").
        assert_eq!(
            eval(all(vec![
                SmartRule::Genre {
                    genre: "Sci-Fi".into(),
                    negated: false
                },
                SmartRule::Year {
                    min: Some(1990),
                    max: Some(1999)
                },
                SmartRule::Finished { value: false },
            ])),
            ["Dark City"]
        );
        assert_eq!(
            eval(all(vec![SmartRule::Finished { value: true }])),
            ["The Matrix"]
        );
        assert_eq!(
            eval(all(vec![SmartRule::Unfinished { value: true }])),
            ["Dark City"]
        );
        assert_eq!(
            eval(all(vec![SmartRule::Favorite { value: true }])),
            ["Breaking Bad", "The Matrix"]
        );
        assert_eq!(
            eval(all(vec![
                SmartRule::Kind {
                    kinds: vec![MediaKind::Series]
                },
                SmartRule::Rating {
                    min: Some(9.0),
                    max: None
                },
            ])),
            ["Breaking Bad"]
        );
        // Match any: drama OR finished.
        assert_eq!(
            eval(SmartCollectionRules::new(
                MatchMode::Any,
                vec![
                    SmartRule::Genre {
                        genre: "Drama".into(),
                        negated: false
                    },
                    SmartRule::Finished { value: true },
                ],
            )),
            ["Breaking Bad", "The Matrix"]
        );
        // Stored collection evaluates identically.
        let stored = db
            .create_smart_collection(
                profile.id,
                "Unfinished",
                &all(vec![SmartRule::Unfinished { value: true }]),
                NOW,
            )
            .unwrap();
        let items = db.evaluate_smart_collection(stored.id).unwrap().unwrap();
        assert_eq!(titles(&items), ["Dark City"]);

        // Membership is live: finishing Dark City moves it out of
        // Unfinished and into Finished with no bookkeeping.
        let dark_city = MediaId::imdb("tt0118929").unwrap();
        db.save_playback_progress(
            profile.id,
            &dark_city,
            None,
            WatchProgress::new(6_000.0, 6_000.0).unwrap(),
            NOW + 60,
        )
        .unwrap();
        // (Its earlier progress row is replaced; no history row
        // keeps it unfinished.)
        assert!(eval(all(vec![SmartRule::Unfinished { value: true }])).is_empty());
        assert_eq!(
            eval(all(vec![SmartRule::Finished { value: true }])),
            ["Dark City", "The Matrix"]
        );
    }

    #[test]
    fn evaluation_is_profile_scoped() {
        let (db, profile) = seeded_db();
        let other = Profile::new("Other");
        db.create_profile(&other, NOW).unwrap();
        // Other profile has an empty library: nothing matches, and
        // Alex's smart collections are not listed for them.
        let rules = SmartCollectionRules::new(
            MatchMode::All,
            vec![SmartRule::Genre {
                genre: "Sci-Fi".into(),
                negated: false,
            }],
        );
        assert!(db
            .evaluate_smart_collection_rules(other.id, &rules)
            .unwrap()
            .is_empty());
        db.create_smart_collection(profile.id, "Sci-fi", &rules, NOW)
            .unwrap();
        assert!(db.list_smart_collections(other.id).unwrap().is_empty());
        assert_eq!(db.list_smart_collections(profile.id).unwrap().len(), 1);
    }

    #[test]
    fn stored_future_rules_fail_closed() {
        let (db, profile) = seeded_db();
        let rules =
            SmartCollectionRules::new(MatchMode::All, vec![SmartRule::Favorite { value: true }]);
        let created = db
            .create_smart_collection(profile.id, "Favorites", &rules, NOW)
            .unwrap();
        // Simulate a newer build's rule set landing in the row.
        db.connection()
            .execute(
                "UPDATE smart_collections SET rules_json = ?1 WHERE id = ?2",
                params![
                    r#"{"version":2,"match_mode":"all","rules":[{"type":"favorite","value":true}]}"#,
                    created.id.to_string()
                ],
            )
            .unwrap();
        let err = db.get_smart_collection(created.id).unwrap_err();
        assert!(matches!(err, DbError::InvalidData(_)), "{err}");
        // List isolates the unreadable row instead of failing;
        // it is reported separately and stays deletable by id.
        assert!(db.list_smart_collections(profile.id).unwrap().is_empty());
        assert_eq!(
            db.unreadable_smart_collections(profile.id).unwrap(),
            vec![(created.id, "Favorites".to_owned())]
        );
        assert!(db.evaluate_smart_collection(created.id).is_err());
        assert!(db.delete_smart_collection(created.id).unwrap());
        assert!(db
            .unreadable_smart_collections(profile.id)
            .unwrap()
            .is_empty());
    }

    fn fav_rules() -> SmartCollectionRules {
        SmartCollectionRules::new(MatchMode::All, vec![SmartRule::Favorite { value: true }])
    }

    #[test]
    fn create_and_update_enforce_canonical_cross_kind_names() {
        // seeded_db has a manual collection named "Watchlist".
        let (db, profile) = seeded_db();
        for dup in ["Watchlist", " watchlist ", "WATCHLIST"] {
            let err = db
                .create_smart_collection(profile.id, dup, &fav_rules(), NOW)
                .unwrap_err();
            assert!(matches!(err, DbError::Validation(_)), "{dup:?}: {err}");
            assert!(!err.to_string().contains("sqlite"), "{err}");
        }
        // Stored canonical: trimmed, whitespace collapsed.
        let created = db
            .create_smart_collection(profile.id, "  My   Picks\t", &fav_rules(), NOW)
            .unwrap();
        assert_eq!(created.name, "My Picks");
        assert_eq!(
            db.get_smart_collection(created.id).unwrap().unwrap().name,
            "My Picks"
        );
        // Case-insensitive duplicate vs another smart collection.
        assert!(matches!(
            db.create_smart_collection(profile.id, "my picks", &fav_rules(), NOW),
            Err(DbError::Validation(_))
        ));
        // Overlong, control, and bidi-override names are rejected.
        for bad in [
            "x".repeat(81),
            "x".repeat(100_000),
            "bad\u{7}name".to_owned(),
            "\u{202e}evil\nname".to_owned(),
        ] {
            assert!(
                matches!(
                    db.create_smart_collection(profile.id, &bad, &fav_rules(), NOW),
                    Err(DbError::Validation(_))
                ),
                "{bad:?}"
            );
        }
        assert_eq!(db.list_smart_collections(profile.id).unwrap().len(), 1);

        // Update: cannot rename onto the manual collection, but
        // re-casing its own name is fine.
        assert!(matches!(
            db.update_smart_collection(created.id, " watchlist", &fav_rules(), NOW + 1),
            Err(DbError::Validation(_))
        ));
        assert!(db
            .update_smart_collection(created.id, "MY PICKS", &fav_rules(), NOW + 1)
            .unwrap());
        assert_eq!(
            db.get_smart_collection(created.id).unwrap().unwrap().name,
            "MY PICKS"
        );
    }

    #[test]
    fn smart_names_allow_legitimate_marks_reject_overrides() {
        // I-10: the DB write path must accept exactly what core
        // accepts — ZWNJ/ZWJ, ALM/LRM/RLM, and WJ verbatim — and
        // keep rejecting overrides/isolates and ZWSP/BOM.
        let (db, profile) = seeded_db();
        for name in [
            "فیلم\u{200c}های من", // ZWNJ (Persian spelling)
            "a\u{200d}b",         // ZWJ
            "\u{061c}فيلم",       // ALM
            "Watch\u{200e} list", // LRM
            "فيلم\u{200f}!",      // RLM
            "Watch\u{2060}list",  // WJ
        ] {
            let created = db
                .create_smart_collection(profile.id, name, &fav_rules(), NOW)
                .unwrap_or_else(|err| panic!("{name:?} must be accepted: {err}"));
            assert_eq!(created.name, name);
            assert_eq!(
                db.get_smart_collection(created.id).unwrap().unwrap().name,
                name
            );
        }
        for c in [
            '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
            '\u{202e}', // embeddings/overrides
            '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}', // isolates
            '\u{200b}', // ZWSP
            '\u{feff}', // BOM
        ] {
            let bad = format!("bad{c}name");
            assert!(
                matches!(
                    db.create_smart_collection(profile.id, &bad, &fav_rules(), NOW),
                    Err(DbError::Validation(_))
                ),
                "U+{:04X} must be rejected",
                c as u32
            );
        }
        // A name of only invisible marks renders empty: rejected.
        assert!(matches!(
            db.create_smart_collection(profile.id, " \u{200f} ", &fav_rules(), NOW),
            Err(DbError::Validation(_))
        ));
    }

    #[test]
    fn create_and_update_enforce_strict_rule_sets() {
        let (db, profile) = seeded_db();
        let contradictory = SmartCollectionRules::new(
            MatchMode::All,
            vec![
                SmartRule::Favorite { value: true },
                SmartRule::Favorite { value: false },
            ],
        );
        assert!(matches!(
            db.create_smart_collection(profile.id, "Contra", &contradictory, NOW),
            Err(DbError::Validation(_))
        ));
        // Semantic duplicates, incl. Unicode genre casing.
        for rules in [
            vec![
                SmartRule::Genre {
                    genre: "CAFÉ".into(),
                    negated: false,
                },
                SmartRule::Genre {
                    genre: "café".into(),
                    negated: false,
                },
            ],
            vec![
                SmartRule::Kind {
                    kinds: vec![MediaKind::Movie, MediaKind::Series],
                },
                SmartRule::Kind {
                    kinds: vec![MediaKind::Series, MediaKind::Movie],
                },
            ],
        ] {
            let rules = SmartCollectionRules::new(MatchMode::All, rules);
            assert!(matches!(
                db.create_smart_collection(profile.id, "Dup", &rules, NOW),
                Err(DbError::Validation(_))
            ));
        }
        assert!(db.list_smart_collections(profile.id).unwrap().is_empty());

        // Under Any, opposite claims each match something: allowed.
        let any = SmartCollectionRules::new(
            MatchMode::Any,
            vec![
                SmartRule::Favorite { value: true },
                SmartRule::Favorite { value: false },
            ],
        );
        let created = db
            .create_smart_collection(profile.id, "Any fav", &any, NOW)
            .unwrap();
        // Update to a contradictory set is rejected, row untouched.
        assert!(matches!(
            db.update_smart_collection(created.id, "Any fav", &contradictory, NOW + 1),
            Err(DbError::Validation(_))
        ));
        assert_eq!(
            db.get_smart_collection(created.id).unwrap().unwrap().rules,
            any
        );
        // Genre labels are stored trimmed (canonical).
        let padded = SmartCollectionRules::new(
            MatchMode::All,
            vec![SmartRule::Genre {
                genre: " Sci-Fi ".into(),
                negated: false,
            }],
        );
        let created = db
            .create_smart_collection(profile.id, "Padded", &padded, NOW)
            .unwrap();
        assert_eq!(
            created.rules.rules,
            vec![SmartRule::Genre {
                genre: "Sci-Fi".into(),
                negated: false
            }]
        );
    }

    #[test]
    fn create_enforces_per_profile_cap_and_profile_existence() {
        let (db, profile) = seeded_db();
        // Nonexistent profile: typed error, not a raw FK failure.
        let err = db
            .create_smart_collection(Uuid::new_v4(), "Nope", &fav_rules(), NOW)
            .unwrap_err();
        assert!(matches!(err, DbError::Validation(_)), "{err}");
        assert!(!err.to_string().contains("sqlite"), "{err}");

        // Fill the profile to the cap directly (legacy/imported
        // rows count too), then one more create is rejected.
        for index in 0..lighthouse_core::MAX_EXPORT_COLLECTIONS {
            db.connection()
                .execute(
                    "INSERT INTO smart_collections \
                         (id, profile_id, name, rules_json, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![
                        Uuid::new_v4().to_string(),
                        profile.id.to_string(),
                        format!("Cap {index}"),
                        r#"{"version":1,"match_mode":"all","rules":[{"type":"favorite","value":true}]}"#,
                        NOW,
                    ],
                )
                .unwrap();
        }
        let err = db
            .create_smart_collection(profile.id, "One more", &fav_rules(), NOW)
            .unwrap_err();
        assert!(matches!(err, DbError::Validation(_)), "{err}");
        assert_eq!(
            db.list_smart_collections(profile.id).unwrap().len(),
            lighthouse_core::MAX_EXPORT_COLLECTIONS
        );
    }

    #[test]
    fn list_isolates_corrupt_rows_and_delete_stays_reachable() {
        let (db, profile) = seeded_db();
        let good_a = db
            .create_smart_collection(profile.id, "Good A", &fav_rules(), NOW)
            .unwrap();
        let corrupt = db
            .create_smart_collection(profile.id, "From the future", &fav_rules(), NOW + 1)
            .unwrap();
        let good_b = db
            .create_smart_collection(profile.id, "Good B", &fav_rules(), NOW + 2)
            .unwrap();
        db.connection()
            .execute(
                "UPDATE smart_collections SET rules_json = ?1 WHERE id = ?2",
                params![
                    r#"{"version":2,"match_mode":"all","rules":[{"type":"favorite","value":true}]}"#,
                    corrupt.id.to_string()
                ],
            )
            .unwrap();
        // A row whose id is not even a UUID must not poison the list.
        db.connection()
            .execute(
                "INSERT INTO smart_collections \
                     (id, profile_id, name, rules_json, created_at, updated_at) \
                 VALUES ('not-a-uuid', ?1, 'Bad id', ?2, ?3, ?3)",
                params![
                    profile.id.to_string(),
                    r#"{"version":1,"match_mode":"all","rules":[{"type":"favorite","value":true}]}"#,
                    NOW + 3,
                ],
            )
            .unwrap();

        let listed = db.list_smart_collections(profile.id).unwrap();
        assert_eq!(listed, vec![good_a, good_b]);
        // The future-version row is reported for a delete
        // affordance; the bad-uuid row cannot be addressed by id
        // and is only logged/skipped.
        assert_eq!(
            db.unreadable_smart_collections(profile.id).unwrap(),
            vec![(corrupt.id, "From the future".to_owned())]
        );
        // The corrupt row itself still fails closed on get/evaluate…
        assert!(matches!(
            db.get_smart_collection(corrupt.id),
            Err(DbError::InvalidData(_))
        ));
        assert!(db.evaluate_smart_collection(corrupt.id).is_err());
        // …and remains deletable by id.
        assert!(db.delete_smart_collection(corrupt.id).unwrap());
        assert_eq!(db.list_smart_collections(profile.id).unwrap().len(), 2);
    }

    #[test]
    fn deleting_profile_cascades_smart_collections() {
        let (db, profile) = seeded_db();
        let rules =
            SmartCollectionRules::new(MatchMode::All, vec![SmartRule::Favorite { value: true }]);
        let created = db
            .create_smart_collection(profile.id, "Favorites", &rules, NOW)
            .unwrap();
        assert!(db.delete_profile(profile.id).unwrap());
        assert_eq!(db.get_smart_collection(created.id).unwrap(), None);
    }
}
