//! Viewing statistics: pure aggregation over watch records.
//!
//! No I/O. `lighthouse-db` loads a profile's `watch_history` and
//! `playback_progress` rows (joined with `media_items`) into
//! [`StatisticsRecord`]s and calls [`aggregate_statistics`]; everything
//! else — counting rules, streaks, buckets — lives here so it is
//! testable without a database and cannot drift from the core
//! finished clamp ([`crate::is_finished`]).
//!
//! # Honest definitions (read before rendering any of this)
//!
//! The schema stores position/duration snapshots, not played-time
//! deltas: there is no session start/end and no record of pauses or
//! seeks. Every number below is defined so it never claims more than
//! the data supports, and the UI copy must keep the same honesty
//! (in particular, hours are an *estimate* and must be labeled one).
//!
//! - **Eligible units.** Only canonical playable units count: a movie
//!   (`kind = Movie`, `episode_key = ""`) or one series episode
//!   (`kind = Series`, `episode_key != ""`). Series-level rows,
//!   `Episode`-kind catalog entries, and `Channel`s are excluded from
//!   every statistic — they have no defined finish semantics here.
//!   Identity is `(provider, external_id, episode_key)`; the same
//!   work under two providers counts twice, as everywhere else. A
//!   title whose eligible records disagree on kind (the same
//!   `(provider, external_id)` as both a movie and a series) is
//!   corrupt identity data: the whole title is skipped, in either
//!   input order, rather than counted under whichever kind was
//!   seen first or last.
//! - **Finished** uses the one core rule, [`crate::is_finished`]
//!   (remaining time within `clamp(5% * duration, 30s, 180s)`), on
//!   any history *or* progress record for the unit. Unknown duration
//!   is never finished. Distinct units only: rewatches and duplicate
//!   rows never inflate a count. A series with one finished episode
//!   is one "series with finished episodes", never a "finished
//!   series".
//! - **Estimated watched seconds** is, per distinct unit, the
//!   furthest position ever recorded (clamped to the duration when
//!   known), summed over units. It is *not* measured viewing time:
//!   seeking forward inflates it, rewatching a unit adds nothing,
//!   and time spent paused or rewatching a scene is invisible.
//!   Summing raw `position_secs` over rows would be worse (resumes
//!   and duplicate rows double-count); furthest-position-per-unit is
//!   the least-wrong estimate this schema supports. Label it
//!   "estimated" wherever it is shown. Unknown-duration units
//!   contribute their recorded position, but every unit's
//!   contribution is clamped to one week
//!   ([`crate::MAX_EPISODE_RUNTIME_SECS`]): a corrupt/absurd stored
//!   position (`1e308` s) can never make the estimate absurd or
//!   non-finite. Units are summed in sorted identity order, so the
//!   float total is bit-for-bit deterministic for a given record
//!   set regardless of input order.
//! - **Completion rate** is finished units / started units, where
//!   started means some record has `position > 0` with a known
//!   duration. `None` when nothing has been started (with a known
//!   duration) — never render that as 0%.
//! - **Genres** count once per finished *title* (a 100-episode
//!   series counts the same as a film), deduplicated
//!   case-insensitively within a title, trimmed, empties dropped.
//! - **Activity / streaks** come from `watch_history` only (progress
//!   rows are overwritten in place, so they cannot say which days
//!   you watched). A day is a UTC calendar day
//!   (`floor(watched_at / 86400)`); there is deliberately no timezone
//!   or date dependency, so a late-night session may land on the
//!   neighbouring UTC day. A day is *active* when some eligible
//!   history record that day has `position > 0`. The current streak
//!   counts consecutive active days ending today (UTC, relative to
//!   the caller-supplied `now`), or ending yesterday if today has no
//!   activity yet; future-dated records (clock skew) count toward
//!   totals but never toward streaks or the weekly chart.
//! - **Weekly finishes** are 12 rolling 7-day windows ending at
//!   `now` (not calendar weeks), bucketed by each unit's *first*
//!   finish time — the earliest timestamp among its finished
//!   records (history `watched_at`, or progress `updated_at` when
//!   only progress proves the finish).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{is_finished, MediaId, MediaKind, MAX_EPISODE_RUNTIME_SECS};

/// Seconds in a day; activity buckets are UTC days of this length.
pub const SECONDS_PER_DAY: i64 = 86_400;
/// Seconds in the rolling 7-day windows of
/// [`Statistics::finishes_last_12_weeks`].
pub const SECONDS_PER_WEEK: i64 = 7 * SECONDS_PER_DAY;
/// How many entries [`Statistics::top_genres`] and
/// [`Statistics::top_series`] carry at most.
pub const STATISTICS_TOP_LIMIT: usize = 5;
/// Per-unit cap on the estimated-seconds contribution: one week,
/// the same sane-runtime bound episode runtimes are validated
/// against. See the module docs.
const MAX_UNIT_ESTIMATE_SECS: f64 = MAX_EPISODE_RUNTIME_SECS as f64;

/// Where a [`StatisticsRecord`] came from. The distinction matters:
/// activity/streaks read history only, while finished/estimate/
/// completion read both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatisticsRecordSource {
    /// A `watch_history` row; `at` is its `watched_at`.
    History,
    /// A `playback_progress` row; `at` is its `updated_at`.
    Progress,
}

/// One position/duration snapshot for one playable unit, with the
/// title metadata statistics need. Built by `lighthouse-db` from a
/// history/progress row joined with its `media_items` row.
#[derive(Debug, Clone, PartialEq)]
pub struct StatisticsRecord {
    /// Title identity (library key).
    pub media_id: MediaId,
    /// Movie / series / episode / channel, from `media_items`.
    pub kind: MediaKind,
    /// Display title, from `media_items`.
    pub title: String,
    /// Genre labels, from `media_items.genres_json` (empty when the
    /// stored JSON is corrupt — that is "no genres", never an error).
    pub genres: Vec<String>,
    /// `""` for a movie / series-level row, `"s01e02"` for an episode.
    pub episode_key: String,
    /// Recorded playback position in seconds.
    pub position_secs: f64,
    /// Recorded runtime in seconds; `0.0` when unknown.
    pub duration_secs: f64,
    /// Unix seconds: `watched_at` (history) or `updated_at`
    /// (progress).
    pub at: i64,
    /// History or progress (see [`StatisticsRecordSource`]).
    pub source: StatisticsRecordSource,
}

/// One genre and how many finished titles carry it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenreCount {
    /// Display casing (a casing actually seen in the data).
    pub genre: String,
    /// Distinct finished titles tagged with this genre.
    pub titles: u64,
}

/// One series ranked by finished-episode count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeriesEpisodeCount {
    /// Series identity.
    pub media_id: MediaId,
    /// Display title (from the most recent record for the series).
    pub title: String,
    /// Distinct episodes finished.
    pub episodes_finished: u64,
    /// Unix seconds of the most recent first-finish among its
    /// episodes (tie-break input, also displayable).
    pub last_finished_at: i64,
}

/// Activity on one UTC day. Days with neither history activity nor a
/// first finish are omitted (the vec is sparse, sorted ascending);
/// zero-fill in the UI if a dense axis is wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayActivity {
    /// Unix seconds at the start of the UTC day.
    pub day_start_unix: i64,
    /// Distinct eligible units with a `position > 0` history record
    /// that day (duplicate rows for one unit count once).
    pub active_units: u64,
    /// Distinct units whose first finish falls on this day.
    pub finishes: u64,
}

/// Aggregated statistics for one profile. See the module docs for
/// the exact definition of every field; do not relabel them into
/// stronger claims in the UI.
#[derive(Debug, Clone, PartialEq)]
pub struct Statistics {
    /// `true` when the profile has any watch-history row at all
    /// (eligible or not), so the UI can tell "never watched" apart
    /// from "started, nothing finished". `lighthouse-db` widens this
    /// beyond the eligible records it passes in; pure callers get
    /// "any eligible history record".
    pub has_history: bool,
    /// Furthest-position-per-unit estimate, summed. **An estimate,
    /// not measured viewing time** — see module docs. Label it.
    pub estimated_watched_secs: f64,
    /// Distinct movies finished.
    pub movies_finished: u64,
    /// Distinct series episodes finished.
    pub episodes_finished: u64,
    /// Distinct series with at least one finished episode. Not
    /// "series finished" — that is unknowable from this schema.
    pub series_with_finished_episodes: u64,
    /// Distinct finished titles: `movies_finished +
    /// series_with_finished_episodes`.
    pub titles_finished: u64,
    /// Distinct eligible units started with a known duration
    /// (completion-rate denominator).
    pub started_units: u64,
    /// Distinct eligible units finished (completion-rate numerator;
    /// equals `movies_finished + episodes_finished`).
    pub finished_units: u64,
    /// `finished_units / started_units` in `0.0..=1.0`, or `None`
    /// when nothing was started with a known duration.
    pub completion_rate: Option<f64>,
    /// Top genres among finished titles, count descending then
    /// genre ascending; at most [`STATISTICS_TOP_LIMIT`]. Empty
    /// when no finished title carries genre data.
    pub top_genres: Vec<GenreCount>,
    /// Series ranked by finished episodes (descending), then most
    /// recent finish (descending), then title (ascending); at most
    /// [`STATISTICS_TOP_LIMIT`].
    pub top_series: Vec<SeriesEpisodeCount>,
    /// Sparse per-UTC-day activity, ascending. See [`DayActivity`].
    pub activity_by_day: Vec<DayActivity>,
    /// Consecutive active UTC days ending today (or yesterday if
    /// today is inactive so far), relative to `now`.
    pub current_streak_days: u64,
    /// Longest run of consecutive active UTC days, ever (future
    /// days excluded).
    pub longest_streak_days: u64,
    /// First finishes in each of the last 12 rolling 7-day windows
    /// ending at `now`, oldest first: index 11 is the window
    /// `(now - 7d, now]`, index 0 is `(now - 12w, now - 11w]`.
    pub finishes_last_12_weeks: [u64; 12],
}

impl Statistics {
    /// [`estimated_watched_secs`](Self::estimated_watched_secs) in
    /// hours. Still an estimate; label it as one.
    pub fn estimated_hours_watched(&self) -> f64 {
        self.estimated_watched_secs / 3600.0
    }

    /// `true` when there is nothing to show at all: no history, no
    /// started unit, no estimated time.
    pub fn is_empty(&self) -> bool {
        !self.has_history && self.started_units == 0 && self.estimated_watched_secs == 0.0
    }
}

impl Default for Statistics {
    fn default() -> Self {
        Self {
            has_history: false,
            estimated_watched_secs: 0.0,
            movies_finished: 0,
            episodes_finished: 0,
            series_with_finished_episodes: 0,
            titles_finished: 0,
            started_units: 0,
            finished_units: 0,
            completion_rate: None,
            top_genres: Vec::new(),
            top_series: Vec::new(),
            activity_by_day: Vec::new(),
            current_streak_days: 0,
            longest_streak_days: 0,
            finishes_last_12_weeks: [0; 12],
        }
    }
}

/// Whether a record is a canonical countable unit (module docs).
fn is_eligible(kind: MediaKind, episode_key: &str) -> bool {
    matches!(
        (kind, episode_key.is_empty()),
        (MediaKind::Movie, true) | (MediaKind::Series, false)
    )
}

/// Per-unit accumulation while aggregating.
#[derive(Default)]
struct Unit {
    kind: Option<MediaKind>,
    /// Furthest clamped position seen (the estimate contribution).
    furthest_secs: f64,
    started_known_duration: bool,
    first_finished_at: Option<i64>,
}

/// Per-title accumulation (genres / top series).
struct Title {
    kind: MediaKind,
    title: String,
    title_at: i64,
    /// Lowercased genre -> display casing seen for this title.
    genres: BTreeMap<String, String>,
    episodes_finished: u64,
    last_finished_at: Option<i64>,
}

/// Aggregates one profile's records into [`Statistics`]. `now` is
/// Unix seconds, caller-supplied (DB convention), and anchors the
/// streaks and weekly windows. Pure and order-independent: the same
/// set of records in any order yields the same result.
pub fn aggregate_statistics(records: &[StatisticsRecord], now: i64) -> Statistics {
    let mut stats = Statistics::default();
    // BTreeMaps, not HashMaps: iteration (in particular the float
    // estimate sum) must be in sorted identity order so the result
    // is deterministic and input-order-independent.
    // (provider, external_id, episode_key) -> unit.
    let mut units: BTreeMap<(&str, &str, &str), Unit> = BTreeMap::new();
    // (provider, external_id) -> title.
    let mut titles: BTreeMap<(&str, &str), Title> = BTreeMap::new();
    // UTC day number -> distinct active units that day.
    let mut active_by_day: BTreeMap<i64, BTreeSet<(&str, &str, &str)>> = BTreeMap::new();

    // Kind-conflict pre-scan (module docs): a title with eligible,
    // valid records of more than one kind is skipped entirely.
    // Deciding this before accumulating keeps the outcome identical
    // in either input order.
    let mut title_kinds: BTreeMap<(&str, &str), MediaKind> = BTreeMap::new();
    let mut conflicting_titles: BTreeSet<(&str, &str)> = BTreeSet::new();
    for record in records {
        if !is_eligible(record.kind, &record.episode_key)
            || !record.position_secs.is_finite()
            || record.position_secs < 0.0
        {
            continue;
        }
        let title_key = (
            record.media_id.provider.as_str(),
            record.media_id.external_id.as_str(),
        );
        match title_kinds.get(&title_key) {
            Some(kind) if *kind != record.kind => {
                conflicting_titles.insert(title_key);
            }
            Some(_) => {}
            None => {
                title_kinds.insert(title_key, record.kind);
            }
        }
    }

    for record in records {
        if record.source == StatisticsRecordSource::History {
            stats.has_history = true;
        }
        if !is_eligible(record.kind, &record.episode_key) {
            continue;
        }
        if !record.position_secs.is_finite() || record.position_secs < 0.0 {
            continue;
        }
        if conflicting_titles.contains(&(
            record.media_id.provider.as_str(),
            record.media_id.external_id.as_str(),
        )) {
            continue;
        }
        let unit_key = (
            record.media_id.provider.as_str(),
            record.media_id.external_id.as_str(),
            record.episode_key.as_str(),
        );
        let title_key = (unit_key.0, unit_key.1);

        let title = titles.entry(title_key).or_insert_with(|| Title {
            kind: record.kind,
            title: record.title.clone(),
            title_at: record.at,
            genres: BTreeMap::new(),
            episodes_finished: 0,
            last_finished_at: None,
        });
        // Most recent record wins the display title; ties break to
        // the lexicographically smaller title so input order cannot
        // change the output.
        if record.at > title.title_at || (record.at == title.title_at && record.title < title.title)
        {
            title.title.clone_from(&record.title);
            title.title_at = record.at;
        }
        for genre in &record.genres {
            let trimmed = genre.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_lowercase();
            // Keep the lexicographically smallest casing seen, for
            // the same order-independence reason.
            title
                .genres
                .entry(lower)
                .and_modify(|display| {
                    if trimmed < display.as_str() {
                        *display = trimmed.to_owned();
                    }
                })
                .or_insert_with(|| trimmed.to_owned());
        }

        let unit = units.entry(unit_key).or_default();
        unit.kind = Some(record.kind);
        let clamped = if record.duration_secs.is_finite() && record.duration_secs > 0.0 {
            record.position_secs.min(record.duration_secs)
        } else {
            record.position_secs
        }
        .min(MAX_UNIT_ESTIMATE_SECS);
        unit.furthest_secs = unit.furthest_secs.max(clamped);
        if record.position_secs > 0.0
            && record.duration_secs.is_finite()
            && record.duration_secs > 0.0
        {
            unit.started_known_duration = true;
        }
        if is_finished(record.position_secs, record.duration_secs) {
            unit.first_finished_at = Some(match unit.first_finished_at {
                Some(existing) => existing.min(record.at),
                None => record.at,
            });
        }
        if record.source == StatisticsRecordSource::History && record.position_secs > 0.0 {
            active_by_day
                .entry(record.at.div_euclid(SECONDS_PER_DAY))
                .or_default()
                .insert(unit_key);
        }
    }

    // Per-unit rollup: estimate, counts, weekly buckets, finish days.
    let mut finishes_by_day: BTreeMap<i64, u64> = BTreeMap::new();
    let mut finished_titles: BTreeSet<(&str, &str)> = BTreeSet::new();
    for ((provider, external_id, _episode_key), unit) in &units {
        stats.estimated_watched_secs += unit.furthest_secs;
        if unit.started_known_duration {
            stats.started_units += 1;
        }
        let Some(first_finished_at) = unit.first_finished_at else {
            continue;
        };
        stats.finished_units += 1;
        finished_titles.insert((*provider, *external_id));
        match unit.kind {
            Some(MediaKind::Movie) => stats.movies_finished += 1,
            Some(MediaKind::Series) => stats.episodes_finished += 1,
            _ => {}
        }
        *finishes_by_day
            .entry(first_finished_at.div_euclid(SECONDS_PER_DAY))
            .or_default() += 1;
        let age = now.saturating_sub(first_finished_at);
        if (0..12 * SECONDS_PER_WEEK).contains(&age) {
            let weeks_ago = (age / SECONDS_PER_WEEK) as usize;
            stats.finishes_last_12_weeks[11 - weeks_ago] += 1;
        }
        if let Some(title) = titles.get_mut(&(*provider, *external_id)) {
            if title.kind == MediaKind::Series {
                title.episodes_finished += 1;
            }
            title.last_finished_at = Some(match title.last_finished_at {
                Some(existing) => existing.max(first_finished_at),
                None => first_finished_at,
            });
        }
    }
    stats.titles_finished = finished_titles.len() as u64;
    stats.series_with_finished_episodes = finished_titles
        .iter()
        .filter(|key| titles.get(key).is_some_and(|t| t.kind == MediaKind::Series))
        .count() as u64;
    stats.completion_rate = if stats.started_units > 0 {
        Some(stats.finished_units as f64 / stats.started_units as f64)
    } else {
        None
    };

    // Genres: once per finished title.
    let mut genre_counts: BTreeMap<String, GenreCount> = BTreeMap::new();
    for key in &finished_titles {
        let Some(title) = titles.get(key) else {
            continue;
        };
        for (lower, display) in &title.genres {
            let entry = genre_counts
                .entry(lower.clone())
                .or_insert_with(|| GenreCount {
                    genre: display.clone(),
                    titles: 0,
                });
            if display < &entry.genre {
                entry.genre.clone_from(display);
            }
            entry.titles += 1;
        }
    }
    let mut top_genres: Vec<GenreCount> = genre_counts.into_values().collect();
    top_genres.sort_by(|a, b| {
        b.titles
            .cmp(&a.titles)
            .then_with(|| a.genre.to_lowercase().cmp(&b.genre.to_lowercase()))
    });
    top_genres.truncate(STATISTICS_TOP_LIMIT);
    stats.top_genres = top_genres;

    // Top series by finished episodes.
    let mut top_series: Vec<SeriesEpisodeCount> = titles
        .iter()
        .filter(|(_, title)| title.kind == MediaKind::Series && title.episodes_finished > 0)
        .map(|((provider, external_id), title)| SeriesEpisodeCount {
            media_id: MediaId {
                provider: (*provider).to_owned(),
                external_id: (*external_id).to_owned(),
            },
            title: title.title.clone(),
            episodes_finished: title.episodes_finished,
            last_finished_at: title.last_finished_at.unwrap_or(i64::MIN),
        })
        .collect();
    top_series.sort_by(|a, b| {
        b.episodes_finished
            .cmp(&a.episodes_finished)
            .then_with(|| b.last_finished_at.cmp(&a.last_finished_at))
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.media_id.cmp(&b.media_id))
    });
    top_series.truncate(STATISTICS_TOP_LIMIT);
    stats.top_series = top_series;

    // Activity by day: union of history-active days and finish days.
    let days: BTreeSet<i64> = active_by_day
        .keys()
        .chain(finishes_by_day.keys())
        .copied()
        .collect();
    stats.activity_by_day = days
        .into_iter()
        .map(|day| DayActivity {
            day_start_unix: day.saturating_mul(SECONDS_PER_DAY),
            active_units: active_by_day
                .get(&day)
                .map_or(0, |units| units.len() as u64),
            finishes: finishes_by_day.get(&day).copied().unwrap_or(0),
        })
        .collect();

    // Streaks over active days, future days excluded.
    let today = now.div_euclid(SECONDS_PER_DAY);
    let active_days: BTreeSet<i64> = active_by_day
        .keys()
        .copied()
        .filter(|day| *day <= today)
        .collect();
    let mut longest = 0_u64;
    let mut run = 0_u64;
    let mut previous: Option<i64> = None;
    for day in &active_days {
        run = if previous == Some(day - 1) {
            run + 1
        } else {
            1
        };
        longest = longest.max(run);
        previous = Some(*day);
    }
    stats.longest_streak_days = longest;
    let streak_end = if active_days.contains(&today) {
        Some(today)
    } else if active_days.contains(&(today - 1)) {
        Some(today - 1)
    } else {
        None
    };
    if let Some(mut day) = streak_end {
        let mut current = 0_u64;
        while active_days.contains(&day) {
            current += 1;
            day -= 1;
        }
        stats.current_streak_days = current;
    }

    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = SECONDS_PER_DAY;
    /// A UTC midnight, so day arithmetic in tests is exact.
    const NOW: i64 = 20_000 * DAY;

    fn record(
        external_id: &str,
        kind: MediaKind,
        episode_key: &str,
        position_secs: f64,
        duration_secs: f64,
        at: i64,
        source: StatisticsRecordSource,
    ) -> StatisticsRecord {
        StatisticsRecord {
            media_id: MediaId::imdb(external_id).unwrap(),
            kind,
            title: format!("Title {external_id}"),
            genres: Vec::new(),
            episode_key: episode_key.to_owned(),
            position_secs,
            duration_secs,
            at,
            source,
        }
    }

    fn history(
        external_id: &str,
        kind: MediaKind,
        episode_key: &str,
        position_secs: f64,
        duration_secs: f64,
        at: i64,
    ) -> StatisticsRecord {
        record(
            external_id,
            kind,
            episode_key,
            position_secs,
            duration_secs,
            at,
            StatisticsRecordSource::History,
        )
    }

    #[test]
    fn empty_input_is_empty_statistics() {
        let stats = aggregate_statistics(&[], NOW);
        assert_eq!(stats, Statistics::default());
        assert!(stats.is_empty());
        assert_eq!(stats.completion_rate, None);
        assert_eq!(stats.estimated_hours_watched(), 0.0);
    }

    #[test]
    fn finished_uses_core_clamp_not_flat_95_percent() {
        let records = vec![
            // 5 min, 30 s left: finished via the 30 s floor (90%).
            history("tt0000001", MediaKind::Movie, "", 270.0, 300.0, NOW - DAY),
            // 5 min, 30.1 s left: not finished.
            history("tt0000002", MediaKind::Movie, "", 269.9, 300.0, NOW - DAY),
            // 3 h, 360 s left (96.7%): NOT finished via the 180 s
            // ceiling, though flat 95% would call it finished.
            history(
                "tt0000003",
                MediaKind::Movie,
                "",
                10_440.0,
                10_800.0,
                NOW - DAY,
            ),
            // 3 h, exactly 180 s left: finished.
            history(
                "tt0000004",
                MediaKind::Movie,
                "",
                10_620.0,
                10_800.0,
                NOW - DAY,
            ),
            // Unknown duration: never finished.
            history("tt0000005", MediaKind::Movie, "", 7_200.0, 0.0, NOW - DAY),
        ];
        let stats = aggregate_statistics(&records, NOW);
        assert_eq!(stats.movies_finished, 2);
        assert_eq!(stats.finished_units, 2);
        // Started-with-known-duration excludes the unknown-duration
        // unit from the denominator.
        assert_eq!(stats.started_units, 4);
        assert_eq!(stats.completion_rate, Some(0.5));
    }

    #[test]
    fn rewatches_and_duplicates_count_once_and_estimate_is_furthest_position() {
        let records = vec![
            // Same movie: resume rows, a finish, then a rewatch that
            // stops halfway. Counts once; estimate is the furthest
            // position (the finish), not the sum of rows.
            history(
                "tt0000001",
                MediaKind::Movie,
                "",
                1_800.0,
                3_600.0,
                NOW - 3 * DAY,
            ),
            history(
                "tt0000001",
                MediaKind::Movie,
                "",
                3_600.0,
                3_600.0,
                NOW - 2 * DAY,
            ),
            history(
                "tt0000001",
                MediaKind::Movie,
                "",
                3_600.0,
                3_600.0,
                NOW - 2 * DAY,
            ),
            record(
                "tt0000001",
                MediaKind::Movie,
                "",
                900.0,
                3_600.0,
                NOW - DAY,
                StatisticsRecordSource::Progress,
            ),
            // Overshoot past the end clamps to the duration.
            history(
                "tt0000002",
                MediaKind::Movie,
                "",
                4_000.0,
                3_600.0,
                NOW - DAY,
            ),
            // Unknown duration contributes its position as-is.
            history("tt0000003", MediaKind::Movie, "", 600.0, 0.0, NOW - DAY),
        ];
        let stats = aggregate_statistics(&records, NOW);
        assert_eq!(stats.movies_finished, 2);
        assert_eq!(stats.titles_finished, 2);
        assert_eq!(stats.estimated_watched_secs, 3_600.0 + 3_600.0 + 600.0);
        assert!((stats.estimated_hours_watched() - 7_800.0 / 3_600.0).abs() < 1e-9);
    }

    #[test]
    fn episodes_series_and_genres_count_per_title() {
        let mut show = history(
            "tt0000010",
            MediaKind::Series,
            "s01e01",
            3_480.0,
            3_480.0,
            NOW - 2 * DAY,
        );
        show.genres = vec!["Drama".into(), " drama ".into(), "".into()];
        let mut show_e2 = history(
            "tt0000010",
            MediaKind::Series,
            "s01e02",
            3_480.0,
            3_480.0,
            NOW - DAY,
        );
        show_e2.genres = vec!["Drama".into(), "Crime".into()];
        let mut film = history(
            "tt0000011",
            MediaKind::Movie,
            "",
            5_400.0,
            5_400.0,
            NOW - DAY,
        );
        film.genres = vec!["drama".into()];
        // Unfinished title's genres never count.
        let mut abandoned = history("tt0000012", MediaKind::Movie, "", 60.0, 5_400.0, NOW - DAY);
        abandoned.genres = vec!["Horror".into()];
        // Ineligible rows: series-level, episode-kind, channel.
        let series_level = history(
            "tt0000010",
            MediaKind::Series,
            "",
            3_480.0,
            3_480.0,
            NOW - DAY,
        );
        let episode_kind = history(
            "tt0000013",
            MediaKind::Episode,
            "",
            3_480.0,
            3_480.0,
            NOW - DAY,
        );
        let channel = history(
            "tt0000014",
            MediaKind::Channel,
            "",
            3_480.0,
            3_480.0,
            NOW - DAY,
        );

        let stats = aggregate_statistics(
            &[
                show,
                show_e2,
                film,
                abandoned,
                series_level,
                episode_kind,
                channel,
            ],
            NOW,
        );
        assert_eq!(stats.episodes_finished, 2);
        assert_eq!(stats.movies_finished, 1);
        assert_eq!(stats.series_with_finished_episodes, 1);
        assert_eq!(stats.titles_finished, 2);
        // Drama once per finished title (series + film), case-deduped
        // within the series; Crime once; Horror absent.
        assert_eq!(
            stats.top_genres,
            vec![
                GenreCount {
                    genre: "Drama".into(),
                    titles: 2
                },
                GenreCount {
                    genre: "Crime".into(),
                    titles: 1
                },
            ]
        );
        assert_eq!(stats.top_series.len(), 1);
        assert_eq!(stats.top_series[0].episodes_finished, 2);
        assert_eq!(stats.top_series[0].last_finished_at, NOW - DAY);
        // Ineligible rows add nothing to the estimate: 2 episodes +
        // film + abandoned minute.
        assert_eq!(
            stats.estimated_watched_secs,
            3_480.0 + 3_480.0 + 5_400.0 + 60.0
        );
    }

    #[test]
    fn streaks_and_activity_by_day_from_history_only() {
        let mut records = Vec::new();
        // Active: NOW-6, NOW-5, NOW-4 (run of 3), gap, NOW-2, NOW-1,
        // today (run of 3 ending today). Longest 3, current 3.
        for days_ago in [6, 5, 4, 2, 1, 0] {
            records.push(history(
                "tt0000001",
                MediaKind::Movie,
                "",
                60.0,
                3_600.0,
                NOW - days_ago * DAY + 3_600,
            ));
        }
        // Duplicate unit same day: active_units still counts it once;
        // a second unit that day raises it to 2.
        records.push(history(
            "tt0000001",
            MediaKind::Movie,
            "",
            120.0,
            3_600.0,
            NOW + 7_200,
        ));
        records.push(history(
            "tt0000002",
            MediaKind::Movie,
            "",
            120.0,
            3_600.0,
            NOW + 7_200,
        ));
        // Progress-only activity creates no active day; position 0
        // history creates none either.
        records.push(record(
            "tt0000003",
            MediaKind::Movie,
            "",
            120.0,
            3_600.0,
            NOW - 3 * DAY,
            StatisticsRecordSource::Progress,
        ));
        records.push(history(
            "tt0000004",
            MediaKind::Movie,
            "",
            0.0,
            3_600.0,
            NOW - 3 * DAY,
        ));

        let stats = aggregate_statistics(&records, NOW + 8_000);
        assert_eq!(stats.current_streak_days, 3);
        assert_eq!(stats.longest_streak_days, 3);
        let today = stats.activity_by_day.last().unwrap();
        assert_eq!(today.day_start_unix, NOW);
        assert_eq!(today.active_units, 2);
        assert!(stats
            .activity_by_day
            .iter()
            .all(|day| day.day_start_unix != NOW - 3 * DAY));

        // No activity today yet: streak ending yesterday still counts.
        let stats = aggregate_statistics(&records, NOW + DAY + 8_000);
        assert_eq!(stats.current_streak_days, 3);
        // Two inactive days: current streak is over, longest stands.
        let stats = aggregate_statistics(&records, NOW + 2 * DAY + 8_000);
        assert_eq!(stats.current_streak_days, 0);
        assert_eq!(stats.longest_streak_days, 3);
    }

    #[test]
    fn weekly_buckets_are_rolling_windows_by_first_finish() {
        let finished_at =
            |id: &str, at: i64| history(id, MediaKind::Movie, "", 3_600.0, 3_600.0, at);
        let records = vec![
            finished_at("tt0000001", NOW),           // this week (age 0)
            finished_at("tt0000002", NOW - 6 * DAY), // this week
            finished_at("tt0000003", NOW - 7 * DAY), // exactly 1 week ago
            finished_at("tt0000004", NOW - 12 * SECONDS_PER_WEEK + 1), // oldest window
            finished_at("tt0000005", NOW - 12 * SECONDS_PER_WEEK), // outside: excluded
            finished_at("tt0000006", NOW + DAY),     // future: totals only
            // Rewatch finish later must not move the first finish.
            finished_at("tt0000003", NOW),
        ];
        let stats = aggregate_statistics(&records, NOW);
        assert_eq!(stats.movies_finished, 6);
        assert_eq!(stats.finishes_last_12_weeks[11], 2);
        assert_eq!(stats.finishes_last_12_weeks[10], 1);
        assert_eq!(stats.finishes_last_12_weeks[0], 1);
        assert_eq!(stats.finishes_last_12_weeks.iter().sum::<u64>(), 4);
    }

    #[test]
    fn progress_only_finish_counts_but_has_no_history() {
        let records = vec![record(
            "tt0000001",
            MediaKind::Movie,
            "",
            3_600.0,
            3_600.0,
            NOW - DAY,
            StatisticsRecordSource::Progress,
        )];
        let stats = aggregate_statistics(&records, NOW);
        assert!(!stats.has_history);
        assert_eq!(stats.movies_finished, 1);
        assert_eq!(stats.completion_rate, Some(1.0));
        assert_eq!(stats.current_streak_days, 0);
        // The finish day still appears in activity (finishes: 1,
        // active_units: 0 — no history that day).
        assert_eq!(
            stats.activity_by_day,
            vec![DayActivity {
                day_start_unix: NOW - DAY,
                active_units: 0,
                finishes: 1,
            }]
        );
    }

    #[test]
    fn aggregation_is_order_independent() {
        let mut a = history(
            "tt0000001",
            MediaKind::Movie,
            "",
            3_600.0,
            3_600.0,
            NOW - DAY,
        );
        a.genres = vec!["Sci-Fi".into()];
        let mut b = history(
            "tt0000002",
            MediaKind::Movie,
            "",
            3_600.0,
            3_600.0,
            NOW - 2 * DAY,
        );
        b.genres = vec!["sci-fi".into()];
        let forward = aggregate_statistics(&[a.clone(), b.clone()], NOW);
        let backward = aggregate_statistics(&[b, a], NOW);
        assert_eq!(forward, backward);
        assert_eq!(forward.top_genres[0].titles, 2);
    }

    #[test]
    fn kind_conflict_title_is_skipped_order_independently() {
        // STAT-5: same title as a finished movie and a finished
        // series episode. Neither order may count it (and the
        // titles = movies + series invariant must hold); an
        // unrelated title still counts.
        let movie = history(
            "tt0000001",
            MediaKind::Movie,
            "",
            3_600.0,
            3_600.0,
            NOW - DAY,
        );
        let episode = history(
            "tt0000001",
            MediaKind::Series,
            "s01e01",
            3_600.0,
            3_600.0,
            NOW - DAY,
        );
        let other = history(
            "tt0000002",
            MediaKind::Movie,
            "",
            3_600.0,
            3_600.0,
            NOW - DAY,
        );
        let forward = aggregate_statistics(&[movie.clone(), episode.clone(), other.clone()], NOW);
        let backward = aggregate_statistics(&[episode, movie, other], NOW);
        assert_eq!(forward, backward);
        assert_eq!(forward.movies_finished, 1);
        assert_eq!(forward.episodes_finished, 0);
        assert_eq!(forward.series_with_finished_episodes, 0);
        assert_eq!(forward.titles_finished, 1);
        assert_eq!(
            forward.titles_finished,
            forward.movies_finished + forward.series_with_finished_episodes
        );
        assert_eq!(forward.finished_units, 1);
        assert_eq!(forward.estimated_watched_secs, 3_600.0);
        assert!(forward.top_series.is_empty());
    }

    #[test]
    fn estimated_secs_sum_is_deterministic_across_calls_and_order() {
        // STAT-5: one large unit plus many tiny ones — float
        // addition order changes the result, so summation must not
        // follow hash-map iteration order.
        let mut records = vec![history(
            "tt0000000",
            MediaKind::Movie,
            "",
            600_000.0,
            0.0,
            NOW - DAY,
        )];
        for i in 1..=2_000 {
            records.push(history(
                &format!("tt{i:07}"),
                MediaKind::Movie,
                "",
                1e-11,
                0.0,
                NOW - DAY,
            ));
        }
        let first = aggregate_statistics(&records, NOW).estimated_watched_secs;
        for _ in 0..100 {
            assert_eq!(
                aggregate_statistics(&records, NOW)
                    .estimated_watched_secs
                    .to_bits(),
                first.to_bits()
            );
        }
        let mut reversed = records.clone();
        reversed.reverse();
        assert_eq!(
            aggregate_statistics(&reversed, NOW),
            aggregate_statistics(&records, NOW)
        );
    }

    #[test]
    fn absurd_positions_are_clamped_to_a_sane_unit_cap() {
        // STAT-5: stored 1e308 positions must not yield a 1e308 (or
        // infinite) estimate.
        let cap = f64::from(crate::MAX_EPISODE_RUNTIME_SECS);
        let records = vec![
            history("tt0000001", MediaKind::Movie, "", 1e308, 0.0, NOW - DAY),
            history("tt0000002", MediaKind::Movie, "", 1e308, 0.0, NOW - DAY),
            history("tt0000003", MediaKind::Movie, "", 1e308, 1e308, NOW - DAY),
            history(
                "tt0000004",
                MediaKind::Movie,
                "",
                cap + 100_000.0,
                2.0 * cap,
                NOW - DAY,
            ),
        ];
        let stats = aggregate_statistics(&records, NOW);
        assert!(stats.estimated_watched_secs.is_finite());
        assert_eq!(stats.estimated_watched_secs, 4.0 * cap);
        assert!(stats.estimated_hours_watched().is_finite());
    }
}
