//! Next Up derivation and watch-history recording (product P0
//! backend support; rendering/wiring is the app layer's).
//!
//! - [`next_up_episode`] is the pure rule over a series' episodes and
//!   one profile's per-episode progress.
//! - [`MetadataService::next_up`] loads episodes/progress from the
//!   shared database and applies it, and
//!   [`MetadataService::caught_up_series`] batch-answers Next Up
//!   membership for a rail of candidates (LIB-1).
//! - [`MetadataService::record_watch`] is the single write path a
//!   player should call on pause/stop/finish: it appends a
//!   `watch_history` row *and* saves playback progress under the
//!   requested/library ID, so history, statistics, smart collections,
//!   and continue-watching all see the same event. (Before this, the
//!   DB history writer had no production caller.)

use lighthouse_core::{Episode, MediaId, Profile, WatchProgress};

use crate::service::{now_secs, MetadataService, ServiceError};

/// Per-episode progress tuples: `((season, episode), progress,
/// updated_at)` for one series.
type EpisodeProgress = Vec<((u32, u32), WatchProgress, i64)>;

/// Why this episode is next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextUpReason {
    /// No episode started yet: begin at the first episode.
    Start,
    /// An episode is started but unfinished: resume it.
    Resume,
    /// The most recently finished episode has a successor, or —
    /// when the successor chain ends with earlier episodes still
    /// unfinished — the earliest such gap is re-offered (LIB-2).
    NextEpisode,
}

/// The episode a series Play / Next Up card should target.
#[derive(Debug, Clone, PartialEq)]
pub struct NextUp {
    pub episode: Episode,
    pub reason: NextUpReason,
    /// Where to resume inside the episode (`Resume` only, and only
    /// past the core resume floor); `None` means start at 0.
    pub resume_position_secs: Option<f64>,
    /// Seconds remaining in the in-progress episode, when its
    /// duration is known (`Resume` only).
    pub remaining_secs: Option<f64>,
}

/// Pure Next Up rule.
///
/// Episodes are ordered by `(season, episode)` with specials
/// (season 0) after regular seasons. Then:
///
/// 1. Any started-but-unfinished episode wins, most recently updated
///    first (`Resume`) — including one rewound after finishing a
///    later episode.
/// 2. Otherwise the successor of the most recently *finished*
///    episode (by update time, skipping successors that are also
///    finished) is next (`NextEpisode`). A successor beats an
///    earlier gap, so out-of-order viewing keeps moving forward —
///    but when the successor chain ends, the earliest unfinished
///    episode anywhere (untouched, or a zero-position row) is
///    re-offered instead of declaring caught up (LIB-2: finishing
///    only the special, which sorts last, must not hide every
///    regular episode). Caught up (`None`) requires *every*
///    ordered episode finished.
/// 3. With no progress at all, the first episode is next (`Start`).
///
/// `progress` is `(season, episode, progress, updated_at)` tuples for
/// this series only; entries for unknown episodes are ignored for
/// ordering but a finished unknown episode cannot invent a successor.
pub fn next_up_episode(
    episodes: &[Episode],
    progress: &[((u32, u32), WatchProgress, i64)],
) -> Option<NextUp> {
    if episodes.is_empty() {
        return None;
    }
    let mut ordered: Vec<&Episode> = episodes.iter().collect();
    ordered.sort_by_key(|e| (e.season_number == 0, e.season_number, e.episode_number));
    let progress_for = |episode: &Episode| {
        progress
            .iter()
            .find(|((season, number), _, _)| {
                *season == episode.season_number && *number == episode.episode_number
            })
            .map(|(_, progress, updated_at)| (*progress, *updated_at))
    };

    // 1. Resume the most recently touched in-progress episode.
    let mut resume: Option<(&Episode, WatchProgress, i64)> = None;
    for episode in &ordered {
        if let Some((progress, updated_at)) = progress_for(episode) {
            if progress.is_in_progress() && resume.is_none_or(|(_, _, best)| updated_at > best) {
                resume = Some((episode, progress, updated_at));
            }
        }
    }
    if let Some((episode, progress, _)) = resume {
        return Some(NextUp {
            episode: (*episode).clone(),
            reason: NextUpReason::Resume,
            resume_position_secs: progress.resume_position_secs(),
            remaining_secs: (progress.duration_secs > 0.0).then(|| progress.remaining_secs()),
        });
    }

    // 2. Successor of the most recently finished episode.
    let mut latest_finished: Option<(usize, i64)> = None;
    for (index, episode) in ordered.iter().enumerate() {
        if let Some((progress, updated_at)) = progress_for(episode) {
            if progress.is_finished() && latest_finished.is_none_or(|(_, best)| updated_at > best) {
                latest_finished = Some((index, updated_at));
            }
        }
    }
    if let Some((index, _)) = latest_finished {
        let next_episode = |episode: &Episode| NextUp {
            episode: episode.clone(),
            reason: NextUpReason::NextEpisode,
            resume_position_secs: None,
            remaining_secs: None,
        };
        let unfinished = |episode: &Episode| {
            !progress_for(episode).is_some_and(|(progress, _)| progress.is_finished())
        };
        // Successor first (skipping finished successors)...
        if let Some(episode) = ordered[index + 1..].iter().find(|e| unfinished(e)) {
            return Some(next_episode(episode));
        }
        // ...then the earliest gap behind the finished chain
        // (LIB-2). In-progress episodes already returned above, so
        // a gap here is untouched or zero-position. Only when no
        // unfinished episode remains is the series caught up.
        if let Some(episode) = ordered.iter().find(|e| unfinished(e)) {
            return Some(next_episode(episode));
        }
        return None; // Caught up: every ordered episode finished.
    }

    // 3. Nothing started: first episode.
    Some(NextUp {
        episode: (*ordered[0]).clone(),
        reason: NextUpReason::Start,
        resume_position_secs: None,
        remaining_secs: None,
    })
}

impl MetadataService {
    /// Next Up for one series/profile from stored episodes + progress.
    /// `None` when the series has no stored episodes (fetch details
    /// first) or the profile is caught up.
    pub fn next_up(
        &self,
        profile: &Profile,
        series_id: &MediaId,
    ) -> Result<Option<NextUp>, ServiceError> {
        let db = self.lock_db()?;
        let episodes = db.list_episodes(series_id)?;
        if episodes.is_empty() {
            return Ok(None);
        }
        let progress: Vec<((u32, u32), WatchProgress, i64)> = db
            .list_all_playback_progress(profile.id)?
            .into_iter()
            .filter(|entry| entry.media.id == *series_id)
            .filter_map(|entry| {
                entry
                    .episode
                    .map(|episode| (episode, entry.progress, entry.updated_at))
            })
            .collect();
        Ok(next_up_episode(&episodes, &progress))
    }

    /// Which of `series_ids` are caught up and must leave Next Up
    /// (LIB-1): stored episode catalog known *and* every ordered
    /// episode finished — specials included, so an unfinished
    /// special keeps the series listed, and an unwatched gap
    /// behind a finished finale/special is re-offered by
    /// [`next_up_episode`] instead of counting as caught up
    /// (LIB-2). A series with no stored episodes is never
    /// reported caught up: missing catalog data must not drop a
    /// card, it only means membership is unknown until details
    /// are fetched. Phantom progress for episodes outside the
    /// catalog cannot make a series caught up (or invent a
    /// successor). Duplicate candidates are harmless.
    ///
    /// This is the membership answer a Next Up rail needs: it
    /// derives candidates from progress alone and cannot tell a
    /// finished series from one with a next episode. One progress
    /// scan serves the whole batch, unlike calling
    /// [`Self::next_up`] per candidate.
    pub fn caught_up_series(
        &self,
        profile: &Profile,
        series_ids: &[MediaId],
    ) -> Result<std::collections::HashSet<MediaId>, ServiceError> {
        if series_ids.is_empty() {
            return Ok(std::collections::HashSet::new());
        }
        let candidates: std::collections::HashSet<&MediaId> = series_ids.iter().collect();
        let db = self.lock_db()?;
        let mut progress_by_series: std::collections::HashMap<&MediaId, EpisodeProgress> =
            std::collections::HashMap::new();
        for entry in db.list_all_playback_progress(profile.id)? {
            if !candidates.contains(&entry.media.id) {
                continue;
            }
            if let Some(episode) = entry.episode {
                // Key by the candidate's own id so the map borrows
                // from `series_ids`, not the scanned entry.
                let candidate = *candidates
                    .get(&entry.media.id)
                    .expect("candidate checked above");
                progress_by_series.entry(candidate).or_default().push((
                    episode,
                    entry.progress,
                    entry.updated_at,
                ));
            }
        }
        let mut caught_up = std::collections::HashSet::new();
        for series_id in candidates {
            let episodes = db.list_episodes(series_id)?;
            if episodes.is_empty() {
                continue; // Unknown catalog: not caught up.
            }
            let progress = progress_by_series
                .get(series_id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if next_up_episode(&episodes, progress).is_none() {
                caught_up.insert(series_id.clone());
            }
        }
        Ok(caught_up)
    }

    /// Record one viewing event at the current time: append watch
    /// history and save playback progress, keyed by the
    /// requested/library `media_id` (never an addon-claimed alias).
    /// Returns the history row id, or `0` when the checkpoint was
    /// a regressed write (H-3) and nothing was recorded. Call on
    /// pause/stop/finish — not on every position tick
    /// (progress-only ticks would flood history;
    /// use the DB progress writer directly for those if needed).
    pub fn record_watch(
        &self,
        profile: &Profile,
        media_id: &MediaId,
        episode: Option<(u32, u32)>,
        progress: WatchProgress,
    ) -> Result<i64, ServiceError> {
        self.record_watch_at(profile, media_id, episode, progress, now_secs())
    }

    /// [`Self::record_watch`] with an explicit timestamp (imports,
    /// tests, clock-skew correction).
    pub fn record_watch_at(
        &self,
        profile: &Profile,
        media_id: &MediaId,
        episode: Option<(u32, u32)>,
        progress: WatchProgress,
        watched_at: i64,
    ) -> Result<i64, ServiceError> {
        // Normalize exactly as the progress writer does (clamp
        // overshoot, reject negative/non-finite) so history and
        // progress rows can never disagree.
        let progress = WatchProgress::new(progress.position_secs, progress.duration_secs)
            .map_err(lighthouse_db::DbError::from)?;
        let db = self.lock_db()?;
        // H-3: a regressed checkpoint (failed fallback attempt
        // erroring near 0 over a saved resume point, or a
        // wrong-cut finished clamp) records nothing — neither
        // history nor progress may regress Continue Watching /
        // Next Up. Stale-timestamp imports still append history
        // (the DB progress guard alone stops ordering rewind).
        if let Some(existing) = db.get_playback_progress(profile.id, media_id, episode)? {
            if lighthouse_db::progress_write_regresses(existing.progress, progress) {
                return Ok(0);
            }
        }
        // History + progress are one checkpoint: a failure (or
        // crash) between the two writes must not leave history
        // claiming a finish that Continue Watching / Next Up
        // (progress-derived) never saw, or vice versa. The
        // finished-transition dedupe inside
        // `save_playback_progress` sees the history row inserted
        // above within the same transaction, so no duplicate
        // history entry is recorded.
        let row_id = db.transaction(|db| {
            let row_id =
                db.record_watch_history(profile.id, media_id, episode, progress, watched_at)?;
            db.save_playback_progress(profile.id, media_id, episode, progress, watched_at)?;
            Ok(row_id)
        })?;
        Ok(row_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighthouse_core::{MediaItem, MediaKind};
    use lighthouse_db::Database;

    fn episodes() -> Vec<Episode> {
        let series = MediaId::imdb("tt0000010").unwrap();
        vec![
            Episode::new(series.clone(), 1, 1, "Pilot"),
            Episode::new(series.clone(), 1, 2, "Second"),
            Episode::new(series.clone(), 2, 1, "Return"),
            Episode::new(series, 0, 1, "Special"),
        ]
    }

    fn progress(position: f64, duration: f64) -> WatchProgress {
        WatchProgress::new(position, duration).unwrap()
    }

    #[test]
    fn next_up_start_resume_next_and_caught_up() {
        let eps = episodes();
        // Start: first regular episode, not the special.
        let next = next_up_episode(&eps, &[]).unwrap();
        assert_eq!(next.reason, NextUpReason::Start);
        assert_eq!(
            (next.episode.season_number, next.episode.episode_number),
            (1, 1)
        );

        // Resume beats next-episode, most recent in-progress wins.
        let next = next_up_episode(
            &eps,
            &[
                ((1, 1), progress(1_800.0, 1_800.0), 100),
                ((1, 2), progress(600.0, 1_800.0), 200),
            ],
        )
        .unwrap();
        assert_eq!(next.reason, NextUpReason::Resume);
        assert_eq!(next.episode.episode_number, 2);
        assert_eq!(next.resume_position_secs, Some(600.0));
        assert_eq!(next.remaining_secs, Some(1_200.0));

        // Finished S1E2 -> S2E1; finished everything regular -> special;
        // finished special too -> caught up.
        let next = next_up_episode(
            &eps,
            &[
                ((1, 1), progress(1_800.0, 1_800.0), 100),
                ((1, 2), progress(1_800.0, 1_800.0), 200),
            ],
        )
        .unwrap();
        assert_eq!(next.reason, NextUpReason::NextEpisode);
        assert_eq!(
            (next.episode.season_number, next.episode.episode_number),
            (2, 1)
        );
        let all_finished: Vec<_> = [(1, 1), (1, 2), (2, 1), (0, 1)]
            .into_iter()
            .enumerate()
            .map(|(i, ep)| (ep, progress(1_800.0, 1_800.0), 100 + i as i64))
            .collect();
        assert!(next_up_episode(&eps, &all_finished).is_none());
        assert!(next_up_episode(&[], &[]).is_none());
    }

    #[test]
    fn next_up_reoffers_gaps_and_special_only_is_not_caught_up() {
        let eps = episodes(); // S1E1, S1E2, S2E1, S0E1 (special last)
        let finished = |episode: (u32, u32), at: i64| (episode, progress(1_800.0, 1_800.0), at);
        let target = |progress: &[((u32, u32), WatchProgress, i64)]| {
            next_up_episode(&eps, progress).map(|next| {
                (
                    next.episode.season_number,
                    next.episode.episode_number,
                    next.reason,
                )
            })
        };

        // LIB-2: only the special finished — every regular episode
        // is unwatched, so this is not caught up.
        assert_eq!(
            target(&[finished((0, 1), 100)]),
            Some((1, 1, NextUpReason::NextEpisode))
        );
        // Finale + special finished, earlier episodes untouched:
        // the earliest gap is re-offered, not "caught up".
        assert_eq!(
            target(&[finished((2, 1), 100), finished((0, 1), 200)]),
            Some((1, 1, NextUpReason::NextEpisode))
        );
        // Gap behind a finished chain: S1E1 untouched (or a
        // zero-position row), everything after it finished.
        assert_eq!(
            target(&[
                finished((1, 2), 100),
                finished((2, 1), 200),
                finished((0, 1), 300),
            ]),
            Some((1, 1, NextUpReason::NextEpisode))
        );
        assert_eq!(
            target(&[
                ((1, 1), progress(0.0, 1_800.0), 50),
                finished((1, 2), 100),
                finished((2, 1), 200),
                finished((0, 1), 300),
            ]),
            Some((1, 1, NextUpReason::NextEpisode))
        );
        // Explicit decision: a successor beats an earlier gap, so
        // out-of-order viewing keeps moving forward; the gap is
        // offered once the chain ends (above), never dropped.
        assert_eq!(
            target(&[finished((1, 2), 100)]),
            Some((2, 1, NextUpReason::NextEpisode))
        );
        // Caught up means every ordered episode finished.
        assert_eq!(
            target(&[
                finished((1, 1), 100),
                finished((1, 2), 200),
                finished((2, 1), 300),
                finished((0, 1), 400),
            ]),
            None
        );
    }

    #[test]
    fn caught_up_series_is_only_known_catalogs_with_every_episode_finished() {
        // LIB-1 membership: a finished series must leave Next Up.
        // The Home row has no episode catalog, so it needs this
        // batch answer from stored episodes + progress. Unknown
        // catalog is *not* caught up (never drop on missing data),
        // a gap behind the finale is not caught up (LIB-2), and an
        // unfinished special keeps the series in Next Up.
        let svc = MetadataService::new(Database::open_in_memory().unwrap()).unwrap();
        let profile = Profile::new("Alex");
        let finished = MediaId::imdb("tt0000010").unwrap();
        let gap = MediaId::imdb("tt0000011").unwrap();
        let special_left = MediaId::imdb("tt0000012").unwrap();
        let unknown_catalog = MediaId::imdb("tt0000013").unwrap();
        let special_only = MediaId::imdb("tt0000014").unwrap();
        {
            let db = svc.lock_db().unwrap();
            db.create_profile(&profile, 1).unwrap();
            for (series, title) in [
                (&finished, "Finished Show"),
                (&gap, "Gap Show"),
                (&special_left, "Special Left Show"),
                (&unknown_catalog, "Unknown Show"),
                (&special_only, "Special Only Show"),
            ] {
                db.upsert_media_item(&MediaItem::new(series.clone(), MediaKind::Series, title), 1)
                    .unwrap();
            }
            // Catalog for all but `unknown_catalog`.
            for series in [&finished, &gap, &special_left, &special_only] {
                for episode in episodes() {
                    let mut episode = episode;
                    episode.series_id = series.clone();
                    db.upsert_episode(&episode).unwrap();
                }
            }
        }
        let watch = |series: &MediaId, episode: (u32, u32), at: i64| {
            svc.record_watch_at(
                &profile,
                series,
                Some(episode),
                progress(1_800.0, 1_800.0),
                at,
            )
            .unwrap();
        };
        // Finale + special + everything: caught up, leaves Next Up.
        for (i, episode) in [(1, 1), (1, 2), (2, 1), (0, 1)].into_iter().enumerate() {
            watch(&finished, episode, 100 + i as i64);
        }
        // Finale + special finished, S1 untouched: gap re-offered.
        watch(&gap, (2, 1), 100);
        watch(&gap, (0, 1), 200);
        // Regulars finished, special untouched: special preserved.
        for (i, episode) in [(1, 1), (1, 2), (2, 1)].into_iter().enumerate() {
            watch(&special_left, episode, 100 + i as i64);
        }
        // Phantom finished episode, no stored catalog: unknown,
        // not caught up, and no successor is invented.
        watch(&unknown_catalog, (99, 99), 100);
        // Only the special finished: regulars still unwatched.
        watch(&special_only, (0, 1), 100);

        let candidates = vec![
            finished.clone(),
            gap.clone(),
            special_left.clone(),
            unknown_catalog.clone(),
            special_only.clone(),
            finished.clone(), // duplicate candidate is harmless
        ];
        let caught_up = svc.caught_up_series(&profile, &candidates).unwrap();
        assert_eq!(caught_up, [finished.clone()].into_iter().collect());
        assert!(svc.caught_up_series(&profile, &[]).unwrap().is_empty());

        // The single-series rule agrees: finished => None (leaves),
        // gap => earliest gap, special-left => the special.
        assert!(svc.next_up(&profile, &finished).unwrap().is_none());
        let next = svc.next_up(&profile, &gap).unwrap().unwrap();
        assert_eq!(
            (next.episode.season_number, next.episode.episode_number),
            (1, 1)
        );
        let next = svc.next_up(&profile, &special_left).unwrap().unwrap();
        assert_eq!(
            (next.episode.season_number, next.episode.episode_number),
            (0, 1)
        );
    }

    #[test]
    fn record_watch_writes_history_and_progress_and_next_up_reads_it() {
        let svc = MetadataService::new(Database::open_in_memory().unwrap()).unwrap();
        let profile = Profile::new("Alex");
        let series = MediaId::imdb("tt0000010").unwrap();
        {
            let db = svc.lock_db().unwrap();
            db.create_profile(&profile, 1).unwrap();
            db.upsert_media_item(
                &MediaItem::new(series.clone(), MediaKind::Series, "Fixture Show"),
                1,
            )
            .unwrap();
            for episode in episodes() {
                db.upsert_episode(&episode).unwrap();
            }
        }
        // No progress: start at S1E1.
        assert_eq!(
            svc.next_up(&profile, &series).unwrap().unwrap().reason,
            NextUpReason::Start
        );
        // Watch S1E1 to completion: history + progress both written.
        let row = svc
            .record_watch_at(
                &profile,
                &series,
                Some((1, 1)),
                progress(1_800.0, 1_800.0),
                1_000,
            )
            .unwrap();
        assert!(row > 0);
        {
            let db = svc.lock_db().unwrap();
            let saved = db
                .get_playback_progress(profile.id, &series, Some((1, 1)))
                .unwrap()
                .unwrap();
            assert!(saved.progress.is_finished());
            // History is visible through statistics' has_history.
            assert!(db.statistics(profile.id, 2_000).unwrap().has_history);
        }
        let next = svc.next_up(&profile, &series).unwrap().unwrap();
        assert_eq!(next.reason, NextUpReason::NextEpisode);
        assert_eq!(next.episode.episode_number, 2);
        // Invalid progress is rejected, nothing written.
        assert!(svc
            .record_watch_at(
                &profile,
                &series,
                Some((1, 2)),
                WatchProgress {
                    position_secs: f64::NAN,
                    duration_secs: 10.0
                },
                1_100,
            )
            .is_err());
    }
    #[test]
    fn record_watch_regressed_checkpoint_records_nothing() {
        // H-3: saved resume 1200, regressed attempt checkpoint
        // at 5 (and wrong-cut finished clamp) must not append
        // history, clobber progress, or move Next Up.
        let svc = MetadataService::new(Database::open_in_memory().unwrap()).unwrap();
        let profile = Profile::new("Alex");
        let series = MediaId::imdb("tt0000010").unwrap();
        {
            let db = svc.lock_db().unwrap();
            db.create_profile(&profile, 1).unwrap();
            db.upsert_media_item(
                &MediaItem::new(series.clone(), MediaKind::Series, "Fixture Show"),
                1,
            )
            .unwrap();
            for episode in episodes() {
                db.upsert_episode(&episode).unwrap();
            }
        }
        let row = svc
            .record_watch_at(
                &profile,
                &series,
                Some((1, 1)),
                progress(1200.0, 1800.0),
                1000,
            )
            .unwrap();
        assert!(row > 0);
        // Regressed attempt errors at 5 s.
        let row = svc
            .record_watch_at(&profile, &series, Some((1, 1)), progress(5.0, 1800.0), 1060)
            .unwrap();
        assert_eq!(row, 0, "regressed checkpoint must record nothing");
        // Wrong-cut finished clamp: existing 1200 > duration 900.
        let row = svc
            .record_watch_at(
                &profile,
                &series,
                Some((1, 1)),
                progress(900.0, 900.0),
                1120,
            )
            .unwrap();
        assert_eq!(row, 0);
        {
            let db = svc.lock_db().unwrap();
            let saved = db
                .get_playback_progress(profile.id, &series, Some((1, 1)))
                .unwrap()
                .unwrap();
            assert_eq!(saved.progress.position_secs, 1200.0);
            assert_eq!(saved.updated_at, 1000);
            assert!(!saved.progress.is_finished());
        }
        // Next Up still resumes S1E1 at 1200, not next episode.
        let next = svc.next_up(&profile, &series).unwrap().unwrap();
        assert_eq!(next.reason, NextUpReason::Resume);
        assert_eq!(next.resume_position_secs, Some(1200.0));
        // Intentional restart past the resume floor records.
        let row = svc
            .record_watch_at(
                &profile,
                &series,
                Some((1, 1)),
                progress(120.0, 1800.0),
                1200,
            )
            .unwrap();
        assert!(row > 0);
    }
}
