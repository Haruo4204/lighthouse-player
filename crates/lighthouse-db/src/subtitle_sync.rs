//! Scoped subtitle-timing persistence (FINISHING W1a).
//!
//! One row per exact scope — (profile, media identity, episode,
//! source/stream fingerprint, subtitle track key + canonical
//! language) — holding a `lighthouse_core::SubtitleTiming` as exact
//! integers (`delay_ms`, `rate_micro`). Lookup is exact-match on
//! every scope component: there is deliberately **no** fallback
//! to a series-level, other-source, or other-track row, because
//! a correction dialled in for one release/track leaking onto
//! another is the failure this table exists to prevent. A scope
//! with no row restores as identity (no delay, no drift), and
//! saving identity deletes the row, so "reset" and "never set"
//! are the same state.

use lighthouse_core::{MediaId, SubtitleSyncScope, SubtitleTiming};
use rusqlite::{params, Row};
use uuid::Uuid;

use crate::{Database, DbError, Result};

/// One stored scoped subtitle timing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleSyncRecord {
    /// Profile the correction belongs to.
    pub profile_id: Uuid,
    /// Exact scope the correction was dialled in for.
    pub scope: SubtitleSyncScope,
    /// The correction (constant delay + progressive drift).
    pub timing: SubtitleTiming,
    /// Unix seconds of the last save.
    pub updated_at: i64,
}

/// Column list matching [`record_from_row`]'s expected indices.
const COLUMNS: &str = "profile_id, provider, external_id, episode_key, \
                       source_fingerprint, subtitle_track_key, language, \
                       delay_ms, rate_micro, updated_at";

fn record_from_row(row: &Row<'_>) -> Result<SubtitleSyncRecord> {
    let profile_id: String = row.get(0)?;
    let episode_key: String = row.get(3)?;
    let episode = parse_episode_key(&episode_key)?;
    let language: String = row.get(6)?;
    let scope = SubtitleSyncScope::new(
        MediaId {
            provider: row.get(1)?,
            external_id: row.get(2)?,
        },
        episode,
        lighthouse_core::SourceFingerprint::new(row.get::<_, String>(4)?)
            .map_err(|err| DbError::InvalidData(err.to_string()))?,
        lighthouse_core::SubtitleTrackIdentity::new(
            row.get::<_, String>(5)?,
            (!language.is_empty()).then_some(language.as_str()),
        )
        .map_err(|err| DbError::InvalidData(err.to_string()))?,
    )
    .map_err(|err| DbError::InvalidData(err.to_string()))?;
    Ok(SubtitleSyncRecord {
        profile_id: crate::repositories::parse_uuid(&profile_id)?,
        scope,
        // Clamp rather than fail: a corrupt row must not break
        // playback, and the CHECK constraints make this
        // unreachable for rows this crate wrote.
        timing: SubtitleTiming::clamped(row.get::<_, i64>(7)?, row.get::<_, i64>(8)?),
        updated_at: row.get(9)?,
    })
}

/// Inverse of `SubtitleSyncScope::episode_key`.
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

fn language_key(scope: &SubtitleSyncScope) -> &str {
    scope.subtitle.language().map_or("", |tag| tag.as_str())
}

impl Database {
    /// Saves `timing` for exactly `scope` under `profile_id`,
    /// replacing any previous correction for that scope.
    ///
    /// Saving the identity timing deletes the row instead (and
    /// reports whether one existed): reset and never-set are
    /// the same state, and no stale row can resurrect a
    /// correction the user cleared. Returns `true` when a row
    /// was written or deleted. Referential mistakes (unknown
    /// profile/media) error via foreign-key enforcement.
    pub fn save_subtitle_sync(
        &self,
        profile_id: Uuid,
        scope: &SubtitleSyncScope,
        timing: SubtitleTiming,
        now: i64,
    ) -> Result<bool> {
        scope.validate()?;
        if timing.is_identity() {
            return self.clear_subtitle_sync(profile_id, scope);
        }
        self.conn.execute(
            "INSERT INTO subtitle_sync_prefs \
                 (profile_id, provider, external_id, episode_key, \
                  source_fingerprint, subtitle_track_key, language, \
                  delay_ms, rate_micro, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
             ON CONFLICT (profile_id, provider, external_id, episode_key, \
                          source_fingerprint, subtitle_track_key, language) \
             DO UPDATE SET delay_ms = excluded.delay_ms, \
                           rate_micro = excluded.rate_micro, \
                           updated_at = excluded.updated_at",
            params![
                profile_id.to_string(),
                scope.media_id.provider,
                scope.media_id.external_id,
                scope.episode_key(),
                scope.source.as_str(),
                scope.subtitle.track_key(),
                language_key(scope),
                timing.delay_ms(),
                timing.rate_micro(),
                now,
            ],
        )?;
        Ok(true)
    }

    /// The stored record for exactly `scope`, if any. Exact
    /// match on every component — another title, episode,
    /// source, track, language, or profile never matches.
    pub fn get_subtitle_sync(
        &self,
        profile_id: Uuid,
        scope: &SubtitleSyncScope,
    ) -> Result<Option<SubtitleSyncRecord>> {
        scope.validate()?;
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM subtitle_sync_prefs \
             WHERE profile_id = ?1 AND provider = ?2 \
               AND external_id = ?3 AND episode_key = ?4 \
               AND source_fingerprint = ?5 \
               AND subtitle_track_key = ?6 AND language = ?7"
        ))?;
        let mut rows = stmt.query(params![
            profile_id.to_string(),
            scope.media_id.provider,
            scope.media_id.external_id,
            scope.episode_key(),
            scope.source.as_str(),
            scope.subtitle.track_key(),
            language_key(scope),
        ])?;
        match rows.next()? {
            Some(row) => Ok(Some(record_from_row(row)?)),
            None => Ok(None),
        }
    }

    /// The timing to apply when `scope` starts playing: its own
    /// stored correction, or identity when none was saved.
    /// This is the restore half of save/restore — callers never
    /// need to distinguish "no row" from "reset".
    pub fn restore_subtitle_sync(
        &self,
        profile_id: Uuid,
        scope: &SubtitleSyncScope,
    ) -> Result<SubtitleTiming> {
        Ok(self
            .get_subtitle_sync(profile_id, scope)?
            .map_or(SubtitleTiming::IDENTITY, |record| record.timing))
    }

    /// Deletes the correction for exactly `scope`. Returns
    /// whether a row existed.
    pub fn clear_subtitle_sync(&self, profile_id: Uuid, scope: &SubtitleSyncScope) -> Result<bool> {
        scope.validate()?;
        let deleted = self.conn.execute(
            "DELETE FROM subtitle_sync_prefs \
             WHERE profile_id = ?1 AND provider = ?2 \
               AND external_id = ?3 AND episode_key = ?4 \
               AND source_fingerprint = ?5 \
               AND subtitle_track_key = ?6 AND language = ?7",
            params![
                profile_id.to_string(),
                scope.media_id.provider,
                scope.media_id.external_id,
                scope.episode_key(),
                scope.source.as_str(),
                scope.subtitle.track_key(),
                language_key(scope),
            ],
        )?;
        Ok(deleted > 0)
    }

    /// Every stored correction for one profile + title (all
    /// episodes/sources/tracks), newest first. For settings /
    /// storage UI and tests; playback restore uses the exact
    /// [`restore_subtitle_sync`](Self::restore_subtitle_sync).
    pub fn list_subtitle_sync(
        &self,
        profile_id: Uuid,
        media_id: &MediaId,
    ) -> Result<Vec<SubtitleSyncRecord>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM subtitle_sync_prefs \
             WHERE profile_id = ?1 AND provider = ?2 AND external_id = ?3 \
             ORDER BY updated_at DESC, episode_key, source_fingerprint, \
                      subtitle_track_key, language"
        ))?;
        let mut rows = stmt.query(params![
            profile_id.to_string(),
            media_id.provider,
            media_id.external_id
        ])?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            // Corrupt-row isolation (DB-8): one wrong-typed
            // correction must not hide the rest.
            match record_from_row(row) {
                Ok(record) => records.push(record),
                Err(err) => {
                    tracing::warn!(%err, "skipping corrupt subtitle-sync row")
                }
            }
        }
        Ok(records)
    }

    /// Deletes every subtitle correction for a profile (the
    /// clear-history / storage-clear path: these rows are
    /// viewing-history-adjacent). Returns rows deleted.
    pub fn clear_all_subtitle_sync(&self, profile_id: Uuid) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM subtitle_sync_prefs WHERE profile_id = ?1",
            params![profile_id.to_string()],
        )?)
    }
}

#[cfg(test)]
mod tests {
    use lighthouse_core::{
        MediaItem, MediaKind, Profile, SourceFingerprint, SubtitleFpsPreset, SubtitleTrackIdentity,
    };

    use super::*;

    fn seed(db: &Database) -> (Uuid, Uuid) {
        let profile = Profile::new("Alex");
        let other = Profile::new("Other");
        db.create_profile(&profile, 1_700_000_000).unwrap();
        db.create_profile(&other, 1_700_000_000).unwrap();
        for (id, title, kind) in [
            ("tt0133093", "The Matrix", MediaKind::Movie),
            ("tt0903747", "Breaking Bad", MediaKind::Series),
        ] {
            db.upsert_media_item(
                &MediaItem {
                    id: MediaId::imdb(id).unwrap(),
                    kind,
                    title: title.to_owned(),
                    year: None,
                    genres: vec![],
                    poster_url: None,
                    backdrop_url: None,
                    description: None,
                    rating: None,
                },
                1_700_000_000,
            )
            .unwrap();
        }
        (profile.id, other.id)
    }

    fn scope(
        media: &str,
        episode: Option<(u32, u32)>,
        source: &str,
        track_key: &str,
        language: Option<&str>,
    ) -> SubtitleSyncScope {
        SubtitleSyncScope::new(
            MediaId::parse(media).unwrap(),
            episode,
            SourceFingerprint::new(source).unwrap(),
            SubtitleTrackIdentity::new(track_key, language).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn save_restore_round_trip_exact_timing() {
        let db = Database::open_in_memory().unwrap();
        let (profile, _) = seed(&db);
        let scope = scope("imdb:tt0133093", None, "src-aaaa1111", "sub-1", Some("ara"));
        // No row: restore is identity, not an error.
        assert_eq!(
            db.restore_subtitle_sync(profile, &scope).unwrap(),
            SubtitleTiming::IDENTITY
        );
        let timing = SubtitleTiming::IDENTITY
            .with_fps_preset(SubtitleFpsPreset::Fps25To23976)
            .with_delay_ms(350)
            .unwrap();
        assert!(db.save_subtitle_sync(profile, &scope, timing, 100).unwrap());
        // Exact integer round-trip: delay and micro-rate intact.
        let restored = db.restore_subtitle_sync(profile, &scope).unwrap();
        assert_eq!(restored, timing);
        assert_eq!(restored.delay_ms(), 350);
        assert_eq!(restored.rate_micro(), 1_042_708);
        let record = db.get_subtitle_sync(profile, &scope).unwrap().unwrap();
        assert_eq!(record.scope, scope);
        assert_eq!(record.updated_at, 100);
        // Re-save replaces, never duplicates.
        let updated = timing.with_delay_ms(-200).unwrap();
        db.save_subtitle_sync(profile, &scope, updated, 200)
            .unwrap();
        assert_eq!(
            db.list_subtitle_sync(profile, &scope.media_id)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(db.restore_subtitle_sync(profile, &scope).unwrap(), updated);
    }

    #[test]
    fn correction_never_leaks_across_scope_components() {
        let db = Database::open_in_memory().unwrap();
        let (profile, other_profile) = seed(&db);
        let base = scope(
            "imdb:tt0903747",
            Some((1, 1)),
            "src-aaaa1111",
            "sub-1",
            Some("ara"),
        );
        let timing = SubtitleTiming::new(500, 1_042_708).unwrap();
        db.save_subtitle_sync(profile, &base, timing, 100).unwrap();

        // Same scope via the other language spelling restores.
        let same = scope(
            "imdb:tt0903747",
            Some((1, 1)),
            "src-aaaa1111",
            "sub-1",
            Some("ar"),
        );
        assert_eq!(db.restore_subtitle_sync(profile, &same).unwrap(), timing);

        // Every differing component restores identity: other
        // profile, title, episode, series-level row, source,
        // track, and language.
        let leaks = [
            (other_profile, base.clone()),
            (
                profile,
                scope("imdb:tt0133093", None, "src-aaaa1111", "sub-1", Some("ar")),
            ),
            (
                profile,
                scope(
                    "imdb:tt0903747",
                    Some((1, 2)),
                    "src-aaaa1111",
                    "sub-1",
                    Some("ar"),
                ),
            ),
            (
                profile,
                scope("imdb:tt0903747", None, "src-aaaa1111", "sub-1", Some("ar")),
            ),
            (
                profile,
                scope(
                    "imdb:tt0903747",
                    Some((1, 1)),
                    "src-bbbb2222",
                    "sub-1",
                    Some("ar"),
                ),
            ),
            (
                profile,
                scope(
                    "imdb:tt0903747",
                    Some((1, 1)),
                    "src-aaaa1111",
                    "sub-2",
                    Some("ar"),
                ),
            ),
            (
                profile,
                scope(
                    "imdb:tt0903747",
                    Some((1, 1)),
                    "src-aaaa1111",
                    "sub-1",
                    Some("en"),
                ),
            ),
            (
                profile,
                scope(
                    "imdb:tt0903747",
                    Some((1, 1)),
                    "src-aaaa1111",
                    "sub-1",
                    None,
                ),
            ),
        ];
        for (profile_id, other_scope) in leaks {
            assert_eq!(
                db.restore_subtitle_sync(profile_id, &other_scope).unwrap(),
                SubtitleTiming::IDENTITY,
                "leaked into {other_scope:?}"
            );
            assert!(db
                .get_subtitle_sync(profile_id, &other_scope)
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn identity_save_and_clear_delete_the_row() {
        let db = Database::open_in_memory().unwrap();
        let (profile, _) = seed(&db);
        let scope = scope("imdb:tt0133093", None, "src-aaaa1111", "sub-1", Some("en"));
        let timing = SubtitleTiming::delay_only(250).unwrap();
        db.save_subtitle_sync(profile, &scope, timing, 100).unwrap();
        // Saving identity (reset) deletes; restore is identity.
        assert!(db
            .save_subtitle_sync(profile, &scope, SubtitleTiming::IDENTITY, 200)
            .unwrap());
        assert!(db.get_subtitle_sync(profile, &scope).unwrap().is_none());
        assert_eq!(
            db.restore_subtitle_sync(profile, &scope).unwrap(),
            SubtitleTiming::IDENTITY
        );
        // Clearing a missing row reports false, not an error.
        assert!(!db.clear_subtitle_sync(profile, &scope).unwrap());
        db.save_subtitle_sync(profile, &scope, timing, 300).unwrap();
        assert!(db.clear_subtitle_sync(profile, &scope).unwrap());
        // Clear-all is profile-scoped.
        db.save_subtitle_sync(profile, &scope, timing, 400).unwrap();
        assert_eq!(db.clear_all_subtitle_sync(profile).unwrap(), 1);
        assert_eq!(db.clear_all_subtitle_sync(profile).unwrap(), 0);
    }

    #[test]
    fn clear_all_is_profile_scoped_and_list_isolates_corrupt_rows() {
        let db = Database::open_in_memory().unwrap();
        let (profile, other_profile) = seed(&db);
        let scope = scope("imdb:tt0133093", None, "src-aaaa1111", "sub-1", Some("en"));
        let timing = SubtitleTiming::delay_only(250).unwrap();
        db.save_subtitle_sync(profile, &scope, timing, 100).unwrap();
        db.save_subtitle_sync(other_profile, &scope, timing, 100)
            .unwrap();
        // Clearing one profile never touches the other's row.
        assert_eq!(db.clear_all_subtitle_sync(profile).unwrap(), 1);
        assert_eq!(
            db.restore_subtitle_sync(other_profile, &scope).unwrap(),
            timing
        );
        // A corrupt row (bad episode_key, planted directly)
        // is skipped by list instead of hiding the good row,
        // and exact restore of the good scope is unaffected.
        db.conn
            .execute(
                "INSERT INTO subtitle_sync_prefs \
                     (profile_id, provider, external_id, episode_key, \
                      source_fingerprint, subtitle_track_key, language, \
                      delay_ms, rate_micro, updated_at) \
                 VALUES (?1, 'imdb', 'tt0133093', 'bogus', \
                         'src-aaaa1111', 'sub-9', 'en', 100, 1000000, 50)",
                params![other_profile.to_string()],
            )
            .unwrap();
        let listed = db
            .list_subtitle_sync(other_profile, &scope.media_id)
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].timing, timing);
        assert_eq!(
            db.restore_subtitle_sync(other_profile, &scope).unwrap(),
            timing
        );
    }

    #[test]
    fn unknown_profile_or_media_is_rejected() {
        let db = Database::open_in_memory().unwrap();
        let (profile, _) = seed(&db);
        let timing = SubtitleTiming::delay_only(250).unwrap();
        let unknown_media = scope("imdb:tt9999999", None, "src-aaaa1111", "sub-1", Some("en"));
        assert!(db
            .save_subtitle_sync(profile, &unknown_media, timing, 100)
            .is_err());
        let known = scope("imdb:tt0133093", None, "src-aaaa1111", "sub-1", Some("en"));
        assert!(db
            .save_subtitle_sync(Uuid::new_v4(), &known, timing, 100)
            .is_err());
    }
}
