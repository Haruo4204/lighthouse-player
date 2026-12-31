//! `Database::statistics`: load one profile's history + progress
//! records and hand them to the pure aggregation in
//! `lighthouse_core::statistics`, where every counting rule and its
//! honest definition lives. No schema, no persisted aggregates, no
//! cache: compute on tab open, discard on leave. Local-only — this
//! query never leaves the process.

use std::str::FromStr;

use lighthouse_core::{
    aggregate_statistics, MediaId, MediaKind, Statistics, StatisticsRecord, StatisticsRecordSource,
};
use rusqlite::params;
use uuid::Uuid;

use crate::{Database, Result};

/// Every history and progress snapshot for the profile, joined with
/// the title metadata statistics need. One statement; row count is
/// the profile's history size, which at library scale is noise.
/// Parameter: profile id (twice, once per branch).
const STATISTICS_RECORDS_SQL: &str = "\
    SELECT m.provider, m.external_id, m.kind, m.title, m.genres_json, \
           h.episode_key, h.position_secs, h.duration_secs, \
           h.watched_at, 'history' \
    FROM watch_history h \
    JOIN media_items m \
      ON m.provider = h.provider AND m.external_id = h.external_id \
    WHERE h.profile_id = ?1 \
    UNION ALL \
    SELECT m.provider, m.external_id, m.kind, m.title, m.genres_json, \
           p.episode_key, p.position_secs, p.duration_secs, \
           p.updated_at, 'progress' \
    FROM playback_progress p \
    JOIN media_items m \
      ON m.provider = p.provider AND m.external_id = p.external_id \
    WHERE p.profile_id = ?1";

impl Database {
    /// Viewing statistics for one profile, as of `now` (Unix
    /// seconds; anchors streaks and the 12 weekly windows).
    ///
    /// Definitions are `lighthouse_core::statistics`' module docs —
    /// notably: finished uses the core remaining-time clamp,
    /// `estimated_watched_secs` / `estimated_hours_watched()` are
    /// furthest-position **estimates, not measured viewing time**
    /// (label them "estimated" in the UI), activity/streaks are UTC
    /// days from watch history only, and nothing here is persisted
    /// or sent anywhere. Clearing history/progress (or deleting the
    /// profile) erases these numbers completely.
    pub fn statistics(&self, profile_id: Uuid, now: i64) -> Result<Statistics> {
        let mut stmt = self.conn.prepare(STATISTICS_RECORDS_SQL)?;
        let mut rows = stmt.query(params![profile_id.to_string()])?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            // Corrupt-row isolation (DB-8): unknown kind or
            // wrong-typed columns skip the row rather than
            // failing the whole page. An unknown kind is not a
            // countable unit anyway (the core aggregation excludes
            // non-movie/series kinds).
            let parsed = (|| -> crate::Result<Option<StatisticsRecord>> {
                let kind_raw: String = row.get(2)?;
                let Ok(kind) = MediaKind::from_str(&kind_raw) else {
                    return Ok(None);
                };
                let genres_json: String = row.get(4)?;
                // Corrupt genres = no genres for that title, never
                // an error page (doc 33).
                let genres: Vec<String> = serde_json::from_str(&genres_json).unwrap_or_default();
                let source_raw: String = row.get(9)?;
                Ok(Some(StatisticsRecord {
                    media_id: MediaId {
                        provider: row.get(0)?,
                        external_id: row.get(1)?,
                    },
                    kind,
                    title: row.get(3)?,
                    genres,
                    episode_key: row.get(5)?,
                    position_secs: row.get(6)?,
                    duration_secs: row.get(7)?,
                    at: row.get(8)?,
                    source: if source_raw == "history" {
                        StatisticsRecordSource::History
                    } else {
                        StatisticsRecordSource::Progress
                    },
                }))
            })();
            match parsed {
                Ok(Some(record)) => records.push(record),
                Ok(None) => {}
                Err(err) => tracing::warn!(%err, "skipping corrupt statistics row"),
            }
        }
        drop(rows);
        drop(stmt);

        let mut stats = aggregate_statistics(&records, now);
        // `has_history` means any history row at all — including
        // ineligible kinds (channels, series-level) the aggregation
        // rightly ignores for counting — so "never watched" and
        // "watched, nothing countable/finished" stay distinct.
        if !stats.has_history {
            stats.has_history = self.conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM watch_history WHERE profile_id = ?1)",
                params![profile_id.to_string()],
                |row| row.get::<_, bool>(0),
            )?;
        }
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use lighthouse_core::{MediaItem, Profile, WatchProgress};

    use super::*;

    const DAY: i64 = 86_400;
    /// A UTC midnight.
    const NOW: i64 = 20_000 * DAY;

    fn item(external_id: &str, kind: MediaKind, title: &str, genres: &[&str]) -> MediaItem {
        let mut item = MediaItem::new(MediaId::imdb(external_id).unwrap(), kind, title);
        item.genres = genres.iter().map(|genre| (*genre).to_owned()).collect();
        item
    }

    fn seeded_db() -> (Database, Profile, Profile) {
        let db = Database::open_in_memory().unwrap();
        let profile = Profile::new("Alex");
        let other = Profile::new("Other");
        db.create_profile(&profile, NOW).unwrap();
        db.create_profile(&other, NOW).unwrap();

        let film = item("tt0000001", MediaKind::Movie, "Film", &["Drama"]);
        let show = item("tt0000002", MediaKind::Series, "Show", &["Drama", "Crime"]);
        let abandoned = item("tt0000003", MediaKind::Movie, "Abandoned", &["Horror"]);
        for media in [&film, &show, &abandoned] {
            db.upsert_media_item(media, NOW).unwrap();
        }
        let progress =
            |position: f64, duration: f64| WatchProgress::new(position, duration).unwrap();
        // Film finished in history (yesterday), duplicate row too.
        db.record_watch_history(
            profile.id,
            &film.id,
            None,
            progress(5_400.0, 5_400.0),
            NOW - DAY,
        )
        .unwrap();
        db.record_watch_history(
            profile.id,
            &film.id,
            None,
            progress(5_400.0, 5_400.0),
            NOW - DAY,
        )
        .unwrap();
        // Two episodes finished (today, yesterday); a third only in
        // progress, half-watched.
        db.record_watch_history(
            profile.id,
            &show.id,
            Some((1, 1)),
            progress(3_480.0, 3_480.0),
            NOW - DAY,
        )
        .unwrap();
        db.record_watch_history(
            profile.id,
            &show.id,
            Some((1, 2)),
            progress(3_480.0, 3_480.0),
            NOW,
        )
        .unwrap();
        db.save_playback_progress(
            profile.id,
            &show.id,
            Some((1, 3)),
            progress(1_740.0, 3_480.0),
            NOW,
        )
        .unwrap();
        // Abandoned film: started, far from finished.
        db.save_playback_progress(
            profile.id,
            &abandoned.id,
            None,
            progress(600.0, 5_400.0),
            NOW,
        )
        .unwrap();
        // Other profile's finish must never leak into these numbers.
        db.record_watch_history(other.id, &film.id, None, progress(5_400.0, 5_400.0), NOW)
            .unwrap();
        (db, profile, other)
    }

    #[test]
    fn statistics_from_seeded_history_and_progress() {
        let (db, profile, other) = seeded_db();
        let stats = db.statistics(profile.id, NOW + 3_600).unwrap();

        assert!(stats.has_history);
        assert_eq!(stats.movies_finished, 1);
        assert_eq!(stats.episodes_finished, 2);
        assert_eq!(stats.series_with_finished_episodes, 1);
        assert_eq!(stats.titles_finished, 2);
        // Started units: film, 3 episodes, abandoned film.
        assert_eq!(stats.started_units, 5);
        assert_eq!(stats.finished_units, 3);
        assert_eq!(stats.completion_rate, Some(3.0 / 5.0));
        // Furthest position per unit, duplicates counted once:
        // film 5400 + episodes 3480 + 3480 + 1740 + abandoned 600.
        assert_eq!(stats.estimated_watched_secs, 14_700.0);
        assert_eq!(
            stats
                .top_genres
                .iter()
                .map(|g| (g.genre.as_str(), g.titles))
                .collect::<Vec<_>>(),
            [("Drama", 2), ("Crime", 1)]
        );
        assert_eq!(stats.top_series.len(), 1);
        assert_eq!(stats.top_series[0].title, "Show");
        assert_eq!(stats.top_series[0].episodes_finished, 2);
        // History activity yesterday + today: streak of 2.
        assert_eq!(stats.current_streak_days, 2);
        assert_eq!(stats.longest_streak_days, 2);
        // All three first finishes are in the current rolling week.
        assert_eq!(stats.finishes_last_12_weeks[11], 3);

        // Profile isolation.
        let other_stats = db.statistics(other.id, NOW + 3_600).unwrap();
        assert_eq!(other_stats.movies_finished, 1);
        assert_eq!(other_stats.episodes_finished, 0);
        assert_eq!(other_stats.estimated_watched_secs, 5_400.0);
    }

    #[test]
    fn statistics_empty_profile_and_corrupt_genres() {
        let db = Database::open_in_memory().unwrap();
        let profile = Profile::new("Alex");
        db.create_profile(&profile, NOW).unwrap();
        let stats = db.statistics(profile.id, NOW).unwrap();
        assert!(stats.is_empty());
        assert_eq!(stats.completion_rate, None);

        // A finished film whose stored genres_json is corrupt counts
        // as finished with no genres — not an error.
        let film = item("tt0000001", MediaKind::Movie, "Film", &["Drama"]);
        db.upsert_media_item(&film, NOW).unwrap();
        db.connection()
            .execute(
                "UPDATE media_items SET genres_json = 'not json' WHERE external_id = 'tt0000001'",
                [],
            )
            .unwrap();
        db.record_watch_history(
            profile.id,
            &film.id,
            None,
            WatchProgress::new(5_400.0, 5_400.0).unwrap(),
            NOW,
        )
        .unwrap();
        let stats = db.statistics(profile.id, NOW).unwrap();
        assert_eq!(stats.movies_finished, 1);
        assert!(stats.top_genres.is_empty());
    }

    #[test]
    fn channel_only_history_is_history_but_counts_nothing() {
        let db = Database::open_in_memory().unwrap();
        let profile = Profile::new("Alex");
        db.create_profile(&profile, NOW).unwrap();
        let channel = item("tt0000009", MediaKind::Channel, "Live", &[]);
        db.upsert_media_item(&channel, NOW).unwrap();
        db.record_watch_history(
            profile.id,
            &channel.id,
            None,
            WatchProgress::new(3_600.0, 0.0).unwrap(),
            NOW,
        )
        .unwrap();
        let stats = db.statistics(profile.id, NOW).unwrap();
        // "Watched something" (not the never-watched empty state)…
        assert!(stats.has_history);
        assert!(!stats.is_empty());
        // …but channels have no finish semantics and add no estimate.
        assert_eq!(stats.finished_units, 0);
        assert_eq!(stats.estimated_watched_secs, 0.0);
        assert_eq!(stats.current_streak_days, 0);
    }
}
