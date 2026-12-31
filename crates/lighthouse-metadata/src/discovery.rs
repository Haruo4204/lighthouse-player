//! Discovery completeness (PRODUCT_COMPLETENESS P1): deterministic
//! search re-ranking, local/library + addon result merging with
//! provenance retained across deduplication, genre honesty, and
//! cache-freshness labelling.
//!
//! Everything here is additive: the existing `CatalogRow` /
//! `SearchResults` / `DetailResult` shapes are unchanged (the app
//! constructs them literally), so provenance and freshness are
//! exposed through these types and `*_report` service methods
//! instead of new fields on those structs.
//!
//! Honesty rules:
//! - Ranking is explainable and deterministic: a title-match tier,
//!   then in-library, then the caller's original (deterministic)
//!   order. No popularity/rating signal is invented — an addon
//!   result whose title does not match the query at all (it may
//!   have matched an alias we cannot see) is kept, ranked last,
//!   never silently dropped.
//! - Unknown genres stay unknown: placeholder labels are dropped,
//!   never replaced with a guessed genre, and [`GenreCoverage`]
//!   distinguishes catalog-declared genre options from genres
//!   actually present on the loaded page (which may be partial).
//! - Deduplication never loses attribution: every source that
//!   produced a merged result stays in its provenance list.
//! - Catalog load-more (C-1) is reported per catalog over the
//!   service merge: offset / `has_more` / proven total, cross-page
//!   dedup counts, and partial failures attributed to the
//!   addon/catalog that failed — never flattened into a bare
//!   "added N" that hides which rail broke.

use std::collections::HashMap;

use lighthouse_core::{MediaId, MediaItem};

use crate::service::{CatalogEntry, CatalogError, CatalogPage, CatalogRow, DetailResult};

/// How a result was served, for honest UI labelling ("saved copy,
/// addon unreachable"). `None` on provenance derived from a bare
/// entry, where freshness is genuinely unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheFreshness {
    /// Fetched from the addon for this request.
    Live,
    /// Served from cache within its freshness TTL; no network.
    FreshCache,
    /// Served from cache past its freshness TTL because the refetch
    /// failed or timed out. `fresh_until` is when it stopped being
    /// fresh (Unix seconds).
    StaleCache { fresh_until: i64 },
    /// No data was served (error row, over-cap summary, local item).
    NotServed,
}

impl CacheFreshness {
    pub fn is_stale(self) -> bool {
        matches!(self, CacheFreshness::StaleCache { .. })
    }
}

/// Where one piece of metadata came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetadataSource {
    /// An installed addon catalog (or meta, when `catalog_id` is
    /// `None`).
    Addon {
        addon_id: String,
        addon_name: String,
        catalog_kind: Option<String>,
        catalog_id: Option<String>,
    },
    /// The user's own library (favorites / collections / progress).
    LocalLibrary,
}

/// Provenance of one result: its source, the raw external ID the
/// source used, and cache freshness when known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataProvenance {
    pub source: MetadataSource,
    pub external_id: Option<String>,
    pub freshness: Option<CacheFreshness>,
}

impl CatalogEntry {
    /// Provenance of this entry. Freshness is `None`: a bare entry
    /// does not know whether its row was cached (see
    /// `CatalogPageReport` for per-row freshness).
    pub fn provenance(&self) -> MetadataProvenance {
        MetadataProvenance {
            source: MetadataSource::Addon {
                addon_id: self.addon_id.clone(),
                addon_name: self.addon_name.clone(),
                catalog_kind: Some(self.catalog_kind.clone()),
                catalog_id: Some(self.catalog_id.clone()),
            },
            external_id: Some(self.external_id.clone()),
            freshness: None,
        }
    }

    /// Provenance with the freshness of the row this entry was
    /// served on (S-1/S-4: a stale-served copy must stay labelled
    /// stale through the search merge, not flatten to unknown).
    pub fn provenance_with_freshness(&self, freshness: CacheFreshness) -> MetadataProvenance {
        MetadataProvenance {
            freshness: Some(freshness),
            ..self.provenance()
        }
    }
}

impl CatalogRow {
    /// Provenance of this row as a whole (no single external ID).
    pub fn provenance(&self) -> MetadataProvenance {
        MetadataProvenance {
            source: MetadataSource::Addon {
                addon_id: self.addon_id.clone(),
                addon_name: self.addon_name.clone(),
                catalog_kind: Some(self.catalog_kind.clone()),
                catalog_id: Some(self.catalog_id.clone()),
            },
            external_id: None,
            // CS-11: a bare row cannot distinguish fresh-cache from
            // stale-served, so `from_cache` proves neither — report
            // unknown (`None`); `catalogs_report` carries the truth.
            freshness: if self.error.is_some() {
                Some(CacheFreshness::NotServed)
            } else if self.from_cache {
                None
            } else {
                Some(CacheFreshness::Live)
            },
        }
    }

    /// Genre options this catalog *declares* it can filter by
    /// (manifest `extra`), or `None` when it declares none. This is
    /// the only genre list that may be presented as complete;
    /// genres present on one loaded page are partial by nature
    /// (see [`CatalogRow::genre_coverage`]).
    ///
    /// Normalized like entry genres (CS-9): placeholder options
    /// (`Unknown`, `N/A`, …) are dropped and case/whitespace
    /// duplicates merged, so a placeholder bucket is never
    /// presented as a real filter. Duplicate or case-variant
    /// `genre` extras are unioned instead of the first one
    /// shadowing the rest; an option-less `genre` extra does not
    /// hide a later one that declares options. `Some` with an
    /// empty list means options were declared but none were real
    /// genres. Capped at [`MAX_DECLARED_GENRES`].
    pub fn declared_genres(&self) -> Option<Vec<String>> {
        let mut declared_any = false;
        let mut options: Vec<&str> = Vec::new();
        for extra in &self.extra {
            if extra.name.eq_ignore_ascii_case("genre") {
                if let Some(extra_options) = &extra.options {
                    declared_any = true;
                    options.extend(extra_options.iter().map(String::as_str));
                }
            }
        }
        declared_any.then(|| normalize_genre_labels(options, MAX_DECLARED_GENRES))
    }

    /// What genre data this loaded row actually carries, so the UI
    /// can label client-side genre filtering as partial instead of
    /// implying the page is the whole catalog.
    pub fn genre_coverage(&self) -> GenreCoverage {
        // CS-9: re-normalize entry genres here too — catalog
        // mapping normalizes on ingest, but DB/direct-constructed
        // items can still carry placeholders and case duplicates,
        // and coverage must not report them as real genre data.
        let mut present: Vec<String> = Vec::new();
        let mut with_genres = 0usize;
        for entry in &self.entries {
            let genres = normalize_genre_labels(
                entry.item.genres.iter().map(String::as_str),
                MAX_GENRES_PER_ITEM,
            );
            if genres.is_empty() {
                continue;
            }
            with_genres += 1;
            for genre in genres {
                let key = genre_key(&genre);
                if !present.iter().any(|g| genre_key(g) == key) {
                    present.push(genre);
                }
            }
        }
        present.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then(a.cmp(b)));
        GenreCoverage {
            declared: self.declared_genres(),
            present,
            entries_with_genres: with_genres,
            entries_without_genres: self.entries.len() - with_genres,
        }
    }
}

/// Pagination state of one catalog, as a snapshot the UI can
/// render without holding the row: identity, offsets, whether
/// another page may exist, how many unique entries are held, and
/// the exact total when (and only when) it is proven.
///
/// `has_more` is a candidate, not a promise — the addon protocol
/// carries no total/`hasMore`, so it only means the last merged
/// page was non-empty from a `skip`-supporting catalog. It becomes
/// exact (`false`) once a merged page is empty or all duplicates.
/// `total` is therefore `None` while `has_more`, for error rows,
/// and for a row accumulated from a non-zero `start_offset` (the
/// earlier pages are not held, so no honest total exists).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogPagination {
    pub addon_id: String,
    pub addon_name: String,
    pub catalog_kind: String,
    pub catalog_id: String,
    pub catalog_name: String,
    /// Offset the accumulated row started at (`0` for a row built
    /// from the first page and extended by load-more).
    pub start_offset: u32,
    /// Offset to fetch next, when another page may exist. Feed it
    /// through `CatalogQuery::next_page` / `with_skip`; merging a
    /// page fetched at any other offset is rejected (see
    /// [`CatalogPage::load_more`]).
    pub next_offset: Option<u32>,
    pub has_more: bool,
    /// Unique entries currently held for this catalog.
    pub loaded: usize,
    /// Exact unique-entry total, when proven (see type docs).
    pub total: Option<usize>,
    /// Attributed failure when this row itself is an error row.
    pub failure: Option<SearchFailure>,
}

impl CatalogRow {
    /// This catalog's pagination snapshot (offset / `has_more` /
    /// proven total), for load-more UI state.
    pub fn pagination(&self) -> CatalogPagination {
        CatalogPagination {
            addon_id: self.addon_id.clone(),
            addon_name: self.addon_name.clone(),
            catalog_kind: self.catalog_kind.clone(),
            catalog_id: self.catalog_id.clone(),
            catalog_name: self.catalog_name.clone(),
            start_offset: self.skip,
            next_offset: self.next_skip,
            has_more: self.has_more(),
            loaded: self.entries.len(),
            total: self.total(),
            failure: self.error.as_ref().map(|message| {
                SearchFailure::from_catalog_error(&CatalogError {
                    addon_id: self.addon_id.clone(),
                    addon_name: self.addon_name.clone(),
                    catalog_kind: self.catalog_kind.clone(),
                    catalog_id: self.catalog_id.clone(),
                    catalog_name: self.catalog_name.clone(),
                    message: message.clone(),
                })
            }),
        }
    }

    /// Merge the next page of this catalog (load-more), reporting
    /// what happened instead of the service merge's bare count.
    ///
    /// The page merges only when it is this same addon/catalog
    /// fetched at exactly [`CatalogPagination::next_offset`]:
    /// entries then deduplicate by media ID across pages (first
    /// wins, order preserved), and an empty/all-duplicate page
    /// terminates pagination. A failed page preserves the
    /// accumulated entries and the retryable offset, attributed in
    /// [`CatalogLoadMore::failure`]. A page for a different
    /// catalog, or fetched at the wrong offset (e.g. a global-skip
    /// fan-out page fetched for another rail, or a replay after
    /// exhaustion), merges nothing and is reported as a
    /// [`LoadMoreRejection`] — it is not an addon failure, and it
    /// cannot resurrect an exhausted catalog or skip entries.
    pub fn load_more(&mut self, next: CatalogRow) -> CatalogLoadMore {
        let mut accum = LoadMoreAccum::default();
        let mut rejections = Vec::new();
        if next.addon_id != self.addon_id
            || next.catalog_kind != self.catalog_kind
            || next.catalog_id != self.catalog_id
        {
            accum.mismatched_catalog = true;
            accum.attempted_offset = Some(next.skip);
            let rejection = LoadMoreRejection::of_row(
                &next,
                LoadMoreRejectionReason::DifferentCatalog,
                self.next_skip,
            );
            accum.rejection = Some(rejection);
        } else {
            merge_load_more_row(self, next, &mut accum, &mut rejections);
        }
        accum.finish(self)
    }
}

impl CatalogPage {
    /// Pagination snapshot per catalog, in row order.
    pub fn pagination(&self) -> Vec<CatalogPagination> {
        self.rows.iter().map(CatalogRow::pagination).collect()
    }

    /// Merge a fetched next page into this accumulated page,
    /// row by row, with a per-catalog report (C-1).
    ///
    /// Each incoming row merges only into the accumulated row of
    /// the same addon/catalog and only at that catalog's expected
    /// `next_offset` (see [`CatalogRow::load_more`]); dedup,
    /// termination, and offset advance are the service merge's.
    /// This is what makes a global-skip fan-out safe to merge:
    /// fetch `catalogs(query.next_page(target_row))`, merge the
    /// whole page, and only catalogs whose expected offset matches
    /// the fetched offset advance — the rest are reported as
    /// offset-mismatch rejections, untouched, not as failures.
    ///
    /// Partial failure stays partial and attributed: catalogs
    /// whose page failed keep their entries and retryable offset
    /// and appear in [`LoadMoreReport::failures`], while catalogs
    /// that answered still advance. Incoming rows for catalogs
    /// not in this page never join it mid-pagination; they are
    /// reported as unknown-catalog rejections.
    pub fn load_more(&mut self, next: CatalogPage) -> LoadMoreReport {
        let mut accums: Vec<LoadMoreAccum> =
            self.rows.iter().map(|_| LoadMoreAccum::default()).collect();
        let mut failures: Vec<SearchFailure> = Vec::new();
        let mut rejections: Vec<LoadMoreRejection> = Vec::new();
        for next_row in next.rows {
            let index = self.rows.iter().position(|row| {
                row.addon_id == next_row.addon_id
                    && row.catalog_kind == next_row.catalog_kind
                    && row.catalog_id == next_row.catalog_id
            });
            match index {
                Some(index) => {
                    let failures_before = accums[index].failure_count;
                    merge_load_more_row(
                        &mut self.rows[index],
                        next_row,
                        &mut accums[index],
                        &mut rejections,
                    );
                    if accums[index].failure_count > failures_before {
                        if let Some(failure) = &accums[index].failure {
                            failures.push(failure.clone());
                        }
                    }
                }
                None => rejections.push(LoadMoreRejection::of_row(
                    &next_row,
                    LoadMoreRejectionReason::UnknownCatalog,
                    None,
                )),
            }
        }
        let catalogs: Vec<CatalogLoadMore> = self
            .rows
            .iter()
            .zip(accums)
            .map(|(row, accum)| accum.finish(row))
            .collect();
        let succeeded_catalogs = catalogs.iter().filter(|c| c.succeeded).count();
        let failed_catalogs = catalogs.iter().filter(|c| c.failed).count();
        let outcome = match (succeeded_catalogs, failed_catalogs) {
            (0, 0) => LoadMoreOutcome::NothingMerged,
            (_, 0) => LoadMoreOutcome::Complete,
            (0, _) => LoadMoreOutcome::TotalFailure,
            _ => LoadMoreOutcome::Partial,
        };
        LoadMoreReport {
            added: catalogs.iter().map(|c| c.added).sum(),
            duplicates: catalogs.iter().map(|c| c.duplicates).sum(),
            attempted_catalogs: catalogs.iter().filter(|c| c.succeeded || c.failed).count(),
            succeeded_catalogs,
            failed_catalogs,
            catalogs,
            failures,
            rejections,
            outcome,
        }
    }
}

/// What happened to one catalog in a load-more round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadMoreStatus {
    /// A page merged and another may exist (`has_more`).
    Advanced,
    /// A page merged and pagination terminated: the proven total
    /// is in the snapshot. Includes the empty/all-duplicate page
    /// that proves exhaustion without adding entries.
    Exhausted,
    /// The fetched page failed; entries and the retryable offset
    /// are preserved, the failure attributed.
    Failed,
    /// One chained page merged and a later one failed (same
    /// catalog, one call): added entries stay, the failed offset
    /// stays retryable.
    PartialFailure,
    /// No page for this catalog was in the fetched page.
    NotAttempted,
    /// A page arrived at an offset other than the expected
    /// `next_offset` and was rejected unmerged.
    OffsetMismatch,
    /// [`CatalogRow::load_more`] was handed a different catalog's
    /// page; nothing merged.
    MismatchedCatalog,
}

/// One catalog's load-more result: post-merge pagination snapshot
/// plus what this round did to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogLoadMore {
    /// Snapshot after the merge attempt.
    pub pagination: CatalogPagination,
    pub status: LoadMoreStatus,
    /// New unique entries this round added.
    pub added: usize,
    /// Incoming entries dropped as duplicates (already held, or
    /// repeated within the incoming page).
    pub duplicates: usize,
    /// Offset of the last page offered for this catalog, merged,
    /// failed, or rejected; `None` when not attempted.
    pub attempted_offset: Option<u32>,
    /// Attributed failure, when a page for this catalog failed.
    pub failure: Option<SearchFailure>,
    /// Last rejection for this catalog, when a page was refused
    /// unmerged (wrong offset / different catalog).
    pub rejection: Option<LoadMoreRejection>,
    /// Whether at least one page merged this round.
    pub succeeded: bool,
    /// Whether at least one page failed this round.
    pub failed: bool,
}

/// Why an incoming page was refused unmerged. A rejection is not
/// an addon failure: nothing was wrong with the addon, the page
/// simply was not this accumulated page's next page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadMoreRejectionReason {
    /// The catalog is not in the accumulated page; a catalog
    /// appearing mid-pagination does not silently join it.
    UnknownCatalog,
    /// Fetched at an offset other than the catalog's expected
    /// `next_offset` (global-skip fan-out for another rail, a
    /// stale/replayed page, or a page for an exhausted catalog).
    OffsetMismatch,
    /// [`CatalogRow::load_more`] handed another catalog's page.
    DifferentCatalog,
}

/// An incoming page refused unmerged, with the identity and
/// offsets needed to diagnose it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadMoreRejection {
    pub addon_id: String,
    pub addon_name: String,
    pub catalog_kind: String,
    pub catalog_id: String,
    pub catalog_name: String,
    pub reason: LoadMoreRejectionReason,
    /// Offset the catalog expected next (`None`: exhausted, in
    /// error, or not in the accumulated page).
    pub expected_offset: Option<u32>,
    /// Offset the refused page was fetched at.
    pub attempted_offset: u32,
    /// The refused row's error, when it was an error row. Kept
    /// for diagnosis; an unknown catalog's error is not counted
    /// as a failure of this accumulated page.
    pub message: Option<String>,
}

impl LoadMoreRejection {
    fn of_row(
        row: &CatalogRow,
        reason: LoadMoreRejectionReason,
        expected_offset: Option<u32>,
    ) -> Self {
        Self {
            addon_id: row.addon_id.clone(),
            addon_name: row.addon_name.clone(),
            catalog_kind: row.catalog_kind.clone(),
            catalog_id: row.catalog_id.clone(),
            catalog_name: row.catalog_name.clone(),
            reason,
            expected_offset,
            attempted_offset: row.skip,
            message: row.error.clone(),
        }
    }
}

/// How complete one load-more round was. Describes the round
/// only: accumulated entries survive every outcome, including
/// `TotalFailure`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LoadMoreOutcome {
    /// Every catalog attempted at its expected offset answered
    /// (rejections for other offsets/catalogs do not taint this;
    /// they are listed separately).
    Complete,
    /// Some catalogs advanced and some failed: the failures are
    /// attributed and their offsets retryable.
    Partial,
    /// Every catalog attempted at its expected offset failed; no
    /// page merged. Never present as partial.
    TotalFailure,
    /// No catalog was attempted at its expected offset: an empty
    /// fetched page, or only unknown-catalog / wrong-offset
    /// rejections. Distinct from failure.
    #[default]
    NothingMerged,
}

/// The result of one [`CatalogPage::load_more`] round: per-catalog
/// snapshots in accumulated row order, attributed failures, and
/// refused pages. Counts are per distinct catalog (a catalog
/// offered two chained pages counts once in each of
/// succeeded/failed it earned).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadMoreReport {
    pub catalogs: Vec<CatalogLoadMore>,
    /// Per-addon/catalog failures, in the order pages were
    /// offered. Rejections are not failures and never appear here.
    pub failures: Vec<SearchFailure>,
    /// Pages refused unmerged (unknown catalog, wrong offset).
    pub rejections: Vec<LoadMoreRejection>,
    pub outcome: LoadMoreOutcome,
    /// New unique entries added across catalogs.
    pub added: usize,
    /// Incoming entries dropped as duplicates across catalogs.
    pub duplicates: usize,
    /// Distinct catalogs attempted at their expected offset
    /// (succeeded and/or failed).
    pub attempted_catalogs: usize,
    pub succeeded_catalogs: usize,
    pub failed_catalogs: usize,
}

impl LoadMoreReport {
    pub fn is_partial(&self) -> bool {
        self.outcome == LoadMoreOutcome::Partial
    }

    /// Whether re-fetching a failed page at its preserved offset
    /// could change the outcome — the flag behind a load-more
    /// Retry action. False when nothing failed, and when every
    /// failure is permanent (reinstall / fan-out cap).
    pub fn retryable(&self) -> bool {
        self.failures.iter().any(|f| f.retryable)
    }

    /// Whether any catalog may have another page, as of this
    /// round's snapshots.
    pub fn has_more(&self) -> bool {
        self.catalogs.iter().any(|c| c.pagination.has_more)
    }

    /// Exact total unique entries across catalogs, only when
    /// every catalog's total is proven.
    pub fn total(&self) -> Option<usize> {
        self.catalogs.iter().map(|c| c.pagination.total).sum()
    }

    /// One catalog's result by identity, for rail-local UI state.
    pub fn catalog(
        &self,
        addon_id: &str,
        catalog_kind: &str,
        catalog_id: &str,
    ) -> Option<&CatalogLoadMore> {
        self.catalogs.iter().find(|c| {
            c.pagination.addon_id == addon_id
                && c.pagination.catalog_kind == catalog_kind
                && c.pagination.catalog_id == catalog_id
        })
    }
}

/// Per-catalog accumulation across the pages offered in one round.
#[derive(Default)]
struct LoadMoreAccum {
    added: usize,
    duplicates: usize,
    attempted_offset: Option<u32>,
    failure: Option<SearchFailure>,
    failure_count: usize,
    rejection: Option<LoadMoreRejection>,
    succeeded: bool,
    failed: bool,
    offset_mismatch: bool,
    mismatched_catalog: bool,
}

impl LoadMoreAccum {
    fn finish(self, row: &CatalogRow) -> CatalogLoadMore {
        let status = if self.succeeded && self.failed {
            LoadMoreStatus::PartialFailure
        } else if self.failed {
            LoadMoreStatus::Failed
        } else if self.succeeded {
            if row.has_more() {
                LoadMoreStatus::Advanced
            } else {
                LoadMoreStatus::Exhausted
            }
        } else if self.mismatched_catalog {
            LoadMoreStatus::MismatchedCatalog
        } else if self.offset_mismatch {
            LoadMoreStatus::OffsetMismatch
        } else {
            LoadMoreStatus::NotAttempted
        };
        CatalogLoadMore {
            pagination: row.pagination(),
            status,
            added: self.added,
            duplicates: self.duplicates,
            attempted_offset: self.attempted_offset,
            failure: self.failure,
            rejection: self.rejection,
            succeeded: self.succeeded,
            failed: self.failed,
        }
    }
}

/// Merge one incoming row into its accumulated counterpart,
/// enforcing offset continuity before delegating dedup /
/// termination / offset advance to the service merge
/// (`CatalogRow::append_page`). Caller has matched identity.
fn merge_load_more_row(
    row: &mut CatalogRow,
    next: CatalogRow,
    accum: &mut LoadMoreAccum,
    rejections: &mut Vec<LoadMoreRejection>,
) {
    accum.attempted_offset = Some(next.skip);
    if Some(next.skip) != row.next_skip {
        accum.offset_mismatch = true;
        let rejection = LoadMoreRejection::of_row(
            &next,
            LoadMoreRejectionReason::OffsetMismatch,
            row.next_skip,
        );
        accum.rejection = Some(rejection.clone());
        rejections.push(rejection);
        return;
    }
    if let Some(message) = &next.error {
        accum.failed = true;
        accum.failure_count += 1;
        accum.failure = Some(SearchFailure::from_catalog_error(&CatalogError {
            addon_id: next.addon_id.clone(),
            addon_name: next.addon_name.clone(),
            catalog_kind: next.catalog_kind.clone(),
            catalog_id: next.catalog_id.clone(),
            catalog_name: next.catalog_name.clone(),
            message: message.clone(),
        }));
        return;
    }
    if let Some(message) = &row.error {
        // An error row with a candidate offset must not absorb a
        // page and keep claiming its old failure over new entries;
        // the caller refetches the first page instead.
        accum.failed = true;
        accum.failure_count += 1;
        accum.failure = Some(SearchFailure::from_catalog_error(&CatalogError {
            addon_id: row.addon_id.clone(),
            addon_name: row.addon_name.clone(),
            catalog_kind: row.catalog_kind.clone(),
            catalog_id: row.catalog_id.clone(),
            catalog_name: row.catalog_name.clone(),
            message: message.clone(),
        }));
        return;
    }
    let incoming = next.entries.len();
    let added = row.append_page(next);
    accum.added += added;
    accum.duplicates += incoming - added;
    accum.succeeded = true;
}

impl DetailResult {
    /// Provenance of these details. The addon *name* is not carried
    /// on `DetailResult`, so it is left empty rather than guessed;
    /// look it up via `list_extensions` if a display name is needed.
    pub fn provenance(&self) -> MetadataProvenance {
        MetadataProvenance {
            source: MetadataSource::Addon {
                addon_id: self.addon_id.clone(),
                addon_name: String::new(),
                catalog_kind: None,
                catalog_id: None,
            },
            external_id: Some(self.external_id.clone()),
            // CS-11: as with a bare row, `from_cache` cannot prove
            // fresh vs stale-served; `details_report` carries that.
            freshness: if self.from_cache {
                None
            } else {
                Some(CacheFreshness::Live)
            },
        }
    }
}

/// Genre data actually present on one loaded catalog row, versus
/// what the catalog declares. `present` is page-local and must not
/// be presented as the catalog's full genre list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenreCoverage {
    /// Manifest-declared genre filter options, if any.
    pub declared: Option<Vec<String>>,
    /// Distinct genres on this page's entries (case-insensitive
    /// dedup, sorted), after placeholder removal.
    pub present: Vec<String>,
    pub entries_with_genres: usize,
    /// Entries whose genre is unknown. Unknown stays unknown:
    /// these must not be counted under any genre.
    pub entries_without_genres: usize,
}

impl GenreCoverage {
    /// True when every loaded entry carries genre data, so a
    /// client-side genre filter over this page hides nothing for
    /// lack of data (it can still be page-partial).
    pub fn is_complete_for_page(&self) -> bool {
        self.entries_without_genres == 0
    }
}

/// Placeholder labels addons send for "no genre". These are not
/// genres; keeping them would fabricate a genre bucket.
const GENRE_PLACEHOLDERS: &[&str] = &[
    "unknown",
    "n/a",
    "na",
    "none",
    "null",
    "-",
    "--",
    "other",
    "misc",
    "miscellaneous",
    "uncategorized",
    "unclassified",
];

/// Bounds on addon-supplied genre labels: a hostile/broken addon
/// must not bloat stored items with thousands of labels.
pub const MAX_GENRES_PER_ITEM: usize = 16;
pub const MAX_GENRE_LABEL_CHARS: usize = 64;
/// Cap on declared genre filter options retained from a manifest
/// (mirrors the addon manifest options cap).
pub const MAX_DECLARED_GENRES: usize = 256;

/// Dedup/placeholder key for a genre label: internal whitespace
/// collapsed, Unicode-lowercased (CS-9: `CAFÉ`/`café` and
/// `Sci  Fi`/`Sci Fi` are the same genre).
fn genre_key(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Normalize genre labels: collapse whitespace, drop empties,
/// placeholders (trailing punctuation ignored, so `Unknown.` is
/// still a placeholder), over-long labels, and duplicates by
/// [`genre_key`] (first casing wins), capped at `cap`.
fn normalize_genre_labels<'a>(
    genres: impl IntoIterator<Item = &'a str>,
    cap: usize,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen_keys: Vec<String> = Vec::new();
    for genre in genres {
        if out.len() >= cap {
            break;
        }
        let label = genre.split_whitespace().collect::<Vec<_>>().join(" ");
        if label.is_empty() || label.chars().count() > MAX_GENRE_LABEL_CHARS {
            continue;
        }
        let key = genre_key(&label);
        let placeholder_key = key.trim_end_matches(['.', '!', '?']);
        if GENRE_PLACEHOLDERS.contains(&placeholder_key) || seen_keys.contains(&key) {
            continue;
        }
        seen_keys.push(key);
        out.push(label);
    }
    out
}

/// Normalize addon genre labels: trim, drop empties, placeholders,
/// over-long labels, and case-insensitive duplicates (first casing
/// wins), capped at [`MAX_GENRES_PER_ITEM`]. An item with no real
/// genre data keeps an empty list — unknown, not invented.
pub fn normalize_genres(genres: Vec<String>) -> Vec<String> {
    normalize_genre_labels(genres.iter().map(String::as_str), MAX_GENRES_PER_ITEM)
}

/// How well a title matches a search query. Ordered worst to best;
/// the ranking key, and the explanation the UI can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TitleMatch {
    /// No visible title match (addon may have matched an alias).
    NoMatch,
    /// Every query token appears somewhere in the title.
    AllTokens,
    /// The title contains the whole query as a substring.
    Substring,
    /// Every query token is a prefix of some title word.
    WordPrefixes,
    /// The title starts with the query, but the query ends
    /// mid-word (`the` in `Theater`, `mat` in `Matrix`).
    MidWordTitlePrefix,
    /// The title starts with the query ending at a word boundary
    /// (`the` in `The Matrix`). Ranked above a mid-word prefix
    /// (CS-10): an exact leading word is a stronger signal than a
    /// fragment of a longer word.
    TitlePrefix,
    /// The title is the query.
    Exact,
}

/// Title/query match key: the shared core folding (S-2), so
/// metadata ranking, library merge, and the app palette all find
/// the same titles — Latin diacritics (`amelie` = `Amélie`) and
/// Arabic variants (harakat/tatweel dropped, إ/أ/آ → ا, ة → ه,
/// ى → ي) fold together. See
/// [`lighthouse_core::normalize_title_for_search`].
fn normalize_title(text: &str) -> String {
    lighthouse_core::normalize_title_for_search(text)
}

/// The best match over every name the title is known by. An obscure title
/// that lists a famous name among its aliases stays behind the famous one.
fn item_match(query: &str, item: &MediaItem) -> TitleMatch {
    let id = &item.id.external_id;
    let mut best = title_match(query, &item.title);
    for name in crate::known::main_names(id).into_iter().flatten() {
        best = best.max(title_match(query, &name));
    }
    crate::known::any_name(id, "", |name| {
        best = best.max(match title_match(query, name) {
            TitleMatch::Exact => TitleMatch::MidWordTitlePrefix,
            matched => matched.min(TitleMatch::WordPrefixes),
        });
        false
    });
    best
}

/// Classify `title` against `query`. Pure and deterministic.
pub fn title_match(query: &str, title: &str) -> TitleMatch {
    let query = normalize_title(query);
    if query.is_empty() {
        return TitleMatch::NoMatch;
    }
    let title = normalize_title(title);
    if title == query {
        return TitleMatch::Exact;
    }
    if let Some(rest) = title.strip_prefix(query.as_str()) {
        // CS-10: a prefix ending at a word boundary ("the" in
        // "the matrix") outranks one ending mid-word ("the" in
        // "theater"); the latter is still a strong signal, just
        // not the same tier.
        return if rest.starts_with(' ') {
            TitleMatch::TitlePrefix
        } else {
            TitleMatch::MidWordTitlePrefix
        };
    }
    let query_tokens: Vec<&str> = query.split(' ').collect();
    let title_words: Vec<&str> = title.split(' ').collect();
    if query_tokens
        .iter()
        .all(|token| title_words.iter().any(|word| word.starts_with(token)))
    {
        return TitleMatch::WordPrefixes;
    }
    if title.contains(&query) {
        return TitleMatch::Substring;
    }
    if query_tokens.iter().all(|token| title.contains(token)) {
        return TitleMatch::AllTokens;
    }
    TitleMatch::NoMatch
}

/// Deterministically re-rank search entries: best title match
/// first, original order preserved within a tier (stable sort), so
/// the deterministic fan-out order remains the tie-break.
pub fn rank_search_entries(query: &str, entries: &mut [CatalogEntry]) {
    // Of two records of one title, the one that shows the name comes first.
    entries.sort_by_key(|entry| {
        std::cmp::Reverse((
            item_match(query, &entry.item),
            title_match(query, &entry.item.title),
        ))
    });
}

/// One merged search result: the display item, whether it is in the
/// user's library, its match tier, every source that produced it,
/// and the addon entry to fetch details from when one exists
/// (`None` for a library-only result whose addon may be gone —
/// the tile must not pretend details are fetchable).
#[derive(Debug, Clone, PartialEq)]
pub struct MergedSearchEntry {
    pub item: MediaItem,
    pub in_library: bool,
    pub title_match: TitleMatch,
    pub provenance: Vec<MetadataProvenance>,
    pub catalog_entry: Option<CatalogEntry>,
}

impl MergedSearchEntry {
    /// True when any source that produced this entry served a
    /// stale cache copy (its refetch failed); the UI must label
    /// it rather than present it as live data.
    pub fn is_stale(&self) -> bool {
        self.provenance
            .iter()
            .any(|p| p.freshness.is_some_and(CacheFreshness::is_stale))
    }
}

/// How complete the addon side of a search was (S-4). Describes
/// the catalog fan-out only: `entries` may still hold library
/// results under `TotalFailure` / `NoSearchableCatalogs`, and the
/// UI must say so instead of claiming addons answered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchOutcome {
    /// Every queried catalog answered and at least one entry
    /// (library or addon) is shown.
    Complete,
    /// Every queried catalog answered; nothing matched anywhere.
    /// A true zero-hit search — distinct from failure.
    Empty,
    /// Some catalogs answered (or library results are shown) and
    /// some failed / were not queried: results are partial and
    /// each failure is attributed in
    /// [`MergedSearchResults::failures`].
    Partial,
    /// Catalogs were queried and every one failed; no addon
    /// answered. Never present as partial.
    TotalFailure,
    /// No catalog was queried at all (no enabled addon declares a
    /// searchable catalog in scope). Not a zero-hit search.
    NoSearchableCatalogs,
    /// Completeness cannot be proven from the inputs (the legacy
    /// entries+errors merge, or a default/blank-query result):
    /// catalogs may have answered empty or never been queried.
    #[default]
    Unknown,
}

/// One attributed search failure (S-4): which addon/catalog
/// failed, why, whether re-running the same search could help
/// (S-3: drives the Retry action), and how many catalogs this
/// record stands for (the over-cap summary row aggregates many).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchFailure {
    pub addon_id: String,
    pub addon_name: String,
    pub catalog_kind: String,
    pub catalog_id: String,
    pub catalog_name: String,
    pub message: String,
    /// Re-running the identical search may succeed (transport,
    /// timeout, HTTP, malformed response). False for failures a
    /// retry cannot change: missing manifest/transport URL
    /// (reinstall) and the fan-out cap (catalogs not queried).
    pub retryable: bool,
    /// Catalogs this record represents: 1, or N for the over-cap
    /// summary (`"N catalog(s) not queried: …"`).
    pub affected_catalogs: usize,
    /// Always [`CacheFreshness::NotServed`]: a failed catalog
    /// served nothing. (A refetch failure with a stale fallback
    /// is a successful stale row, not a failure.)
    pub freshness: CacheFreshness,
}

impl SearchFailure {
    /// Attribute a flattened [`CatalogError`]. `CatalogError`
    /// carries no typed failure kind, so `retryable` /
    /// `affected_catalogs` are derived from the service's own
    /// message shapes; unknown messages default to retryable
    /// (a retry is harmless, hiding it is not).
    pub fn from_catalog_error(error: &CatalogError) -> Self {
        let not_queried = parse_not_queried_count(&error.message);
        let permanent = not_queried.is_some()
            || error.message.contains("reinstall it")
            || error.catalog_name.starts_with("(no ")
            || error.catalog_name.starts_with("(invalid ");
        Self {
            addon_id: error.addon_id.clone(),
            addon_name: error.addon_name.clone(),
            catalog_kind: error.catalog_kind.clone(),
            catalog_id: error.catalog_id.clone(),
            catalog_name: error.catalog_name.clone(),
            message: error.message.clone(),
            retryable: !permanent,
            affected_catalogs: not_queried.unwrap_or(1),
            freshness: CacheFreshness::NotServed,
        }
    }

    fn to_catalog_error(&self) -> CatalogError {
        CatalogError {
            addon_id: self.addon_id.clone(),
            addon_name: self.addon_name.clone(),
            catalog_kind: self.catalog_kind.clone(),
            catalog_id: self.catalog_id.clone(),
            catalog_name: self.catalog_name.clone(),
            message: self.message.clone(),
        }
    }
}

/// `"7 catalog(s) not queried: …"` → `Some(7)` (the service's
/// over-cap summary shape); anything else → `None`.
fn parse_not_queried_count(message: &str) -> Option<usize> {
    let (count, rest) = message.split_once(" catalog(s) not queried:")?;
    if !rest.starts_with(' ') || count.is_empty() {
        return None;
    }
    count.parse().ok().filter(|n| *n > 0)
}

/// Library + addon search results, merged and re-ranked, with the
/// completeness report the UI needs to label empty vs partial vs
/// failed honestly (S-4) and to offer a real retry (S-3).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MergedSearchResults {
    pub entries: Vec<MergedSearchEntry>,
    /// Flattened failures, kept for existing callers; prefer
    /// `failures`, which adds retryable/affected attribution.
    pub errors: Vec<CatalogError>,
    /// Per-addon/catalog failures, in fan-out order.
    pub failures: Vec<SearchFailure>,
    pub outcome: SearchOutcome,
    /// Catalogs in the fan-out (answered + failed + not queried).
    /// `None` when the merge inputs cannot prove it (legacy
    /// entries+errors path); exact from [`merge_search_rows`].
    pub queried_catalogs: Option<usize>,
    /// Catalogs that answered (live, fresh-cache, or stale-served;
    /// empty answers count). `None` on the legacy path.
    pub succeeded_catalogs: Option<usize>,
    /// Catalogs that failed or were not queried (over-cap summary
    /// counts every catalog it stands for).
    pub failed_catalogs: usize,
}

impl MergedSearchResults {
    pub fn is_partial(&self) -> bool {
        self.outcome == SearchOutcome::Partial
    }

    /// Whether at least one addon catalog answered. On the legacy
    /// path this is only provable from an addon-sourced entry.
    pub fn addon_answered(&self) -> bool {
        match self.succeeded_catalogs {
            Some(n) => n > 0,
            None => self.entries.iter().any(|e| {
                e.provenance
                    .iter()
                    .any(|p| matches!(p.source, MetadataSource::Addon { .. }))
            }),
        }
    }

    /// Whether re-running the same search could change the
    /// outcome — the flag behind a Retry action (S-3). False
    /// when nothing failed, and when every failure is permanent
    /// (reinstall / fan-out cap).
    pub fn retryable(&self) -> bool {
        self.failures.iter().any(|f| f.retryable)
    }

    /// Whether any shown entry was served from a stale cache copy.
    pub fn has_stale_results(&self) -> bool {
        self.entries.iter().any(MergedSearchEntry::is_stale)
    }
}

/// Merge local library items with addon search entries.
///
/// - Local items are kept only when their title actually matches
///   (the library is ours; an unmatched library item is noise).
/// - Addon entries are all kept (alias matches are invisible to
///   us), ranked by tier.
/// - Dedup is by [`MediaId`]: the same title from the library and
///   several addons appears once, `in_library` set, with every
///   source in `provenance`. The match tier is the maximum over
///   *all* copies, library included (CS-6): a weaker copy (an
///   addon alias title) never demotes a stronger one. The display
///   item comes from a best-matching copy, preferring an addon
///   copy on a tie (fresher than the stored library copy); the
///   details entry is the best-matching addon copy, when any.
/// - Order: match tier, then in-library first, then first-seen
///   order (library before addons). Fully deterministic for
///   deterministic inputs.
pub fn merge_search_results(
    query: &str,
    local_items: Vec<MediaItem>,
    addon_entries: Vec<CatalogEntry>,
    errors: Vec<CatalogError>,
) -> MergedSearchResults {
    // Legacy flattened inputs: failures gain attribution/retryable,
    // but queried/answered counts and per-entry freshness are
    // unprovable here, so the outcome stays `Unknown` unless
    // entries+failures prove `Partial`. Prefer
    // [`merge_search_rows`] (service: `catalogs_report` rows).
    let failures: Vec<SearchFailure> = errors
        .iter()
        .map(SearchFailure::from_catalog_error)
        .collect();
    merge_search_inner(
        query,
        local_items,
        addon_entries.into_iter().map(|e| (e, None)).collect(),
        failures,
        None,
        None,
    )
}

/// Row-aware merge (S-1/S-4): like [`merge_search_results`], but
/// takes the catalog rows with their per-row [`CacheFreshness`]
/// (from `catalogs_report`) *before* flattening, so provenance
/// keeps live/fresh/stale labelling, error rows become attributed
/// [`SearchFailure`]s, and the outcome/counts distinguish empty,
/// partial, total failure, and no-searchable-catalogs exactly.
/// This is the merge `search_with_library` should feed.
pub fn merge_search_rows(
    query: &str,
    local_items: Vec<MediaItem>,
    rows: Vec<(CatalogRow, CacheFreshness)>,
) -> MergedSearchResults {
    let mut addon_entries: Vec<(CatalogEntry, Option<CacheFreshness>)> = Vec::new();
    let mut failures: Vec<SearchFailure> = Vec::new();
    let mut succeeded = 0usize;
    for (row, freshness) in rows {
        if let Some(message) = &row.error {
            failures.push(SearchFailure::from_catalog_error(&CatalogError {
                addon_id: row.addon_id.clone(),
                addon_name: row.addon_name.clone(),
                catalog_kind: row.catalog_kind.clone(),
                catalog_id: row.catalog_id.clone(),
                catalog_name: row.catalog_name.clone(),
                message: message.clone(),
            }));
        } else {
            succeeded += 1;
            addon_entries.extend(
                row.entries
                    .into_iter()
                    .map(|entry| (entry, Some(freshness))),
            );
        }
    }
    let failed: usize = failures.iter().map(|f| f.affected_catalogs).sum();
    merge_search_inner(
        query,
        local_items,
        addon_entries,
        failures,
        Some(succeeded + failed),
        Some(succeeded),
    )
}

/// Freshness quality for collapsing duplicate provenance from the
/// same source: the freshest label wins, so a live copy is never
/// dragged down by a stale duplicate (or vice versa upgraded
/// without evidence — only labels actually served compete).
fn freshness_rank(freshness: Option<CacheFreshness>) -> (u8, i64) {
    match freshness {
        Some(CacheFreshness::Live) => (4, 0),
        Some(CacheFreshness::FreshCache) => (3, 0),
        Some(CacheFreshness::StaleCache { fresh_until }) => (2, fresh_until),
        Some(CacheFreshness::NotServed) => (1, 0),
        None => (0, 0),
    }
}

/// Add provenance, collapsing a repeat of the same source+external
/// ID into one record carrying the freshest label seen.
fn push_provenance(list: &mut Vec<MetadataProvenance>, provenance: MetadataProvenance) {
    if let Some(existing) = list
        .iter_mut()
        .find(|p| p.source == provenance.source && p.external_id == provenance.external_id)
    {
        if freshness_rank(provenance.freshness) > freshness_rank(existing.freshness) {
            existing.freshness = provenance.freshness;
        }
    } else {
        list.push(provenance);
    }
}

fn merge_search_inner(
    query: &str,
    local_items: Vec<MediaItem>,
    addon_entries: Vec<(CatalogEntry, Option<CacheFreshness>)>,
    failures: Vec<SearchFailure>,
    queried_catalogs: Option<usize>,
    succeeded_catalogs: Option<usize>,
) -> MergedSearchResults {
    struct Slot {
        entry: MergedSearchEntry,
        first_seen: usize,
        /// Whether the display item currently comes from an addon
        /// copy (preferred over the library copy on a tier tie).
        display_is_addon: bool,
        /// Tier of the current `catalog_entry` (details route), so
        /// a later better-matching addon copy replaces it.
        best_addon_tier: Option<TitleMatch>,
    }
    let mut slots: Vec<Slot> = Vec::new();
    let mut by_id: HashMap<MediaId, usize> = HashMap::new();
    let mut seen = 0usize;

    for item in local_items {
        let matched = item_match(query, &item);
        if matched == TitleMatch::NoMatch {
            continue;
        }
        if let Some(&index) = by_id.get(&item.id) {
            let slot = &mut slots[index];
            slot.entry.in_library = true;
            // Duplicate library copy: keep the best tier/display.
            if matched > slot.entry.title_match {
                slot.entry.title_match = matched;
                slot.entry.item = item.clone();
            }
            if !slot
                .entry
                .provenance
                .iter()
                .any(|p| matches!(p.source, MetadataSource::LocalLibrary))
            {
                slot.entry.provenance.push(MetadataProvenance {
                    source: MetadataSource::LocalLibrary,
                    external_id: Some(item.id.external_id.clone()),
                    freshness: None,
                });
            }
            continue;
        }
        by_id.insert(item.id.clone(), slots.len());
        slots.push(Slot {
            first_seen: seen,
            display_is_addon: false,
            best_addon_tier: None,
            entry: MergedSearchEntry {
                title_match: matched,
                item: item.clone(),
                in_library: true,
                provenance: vec![MetadataProvenance {
                    source: MetadataSource::LocalLibrary,
                    external_id: Some(item.id.external_id.clone()),
                    freshness: None,
                }],
                catalog_entry: None,
            },
        });
        seen += 1;
    }

    for (addon_entry, freshness) in addon_entries {
        let provenance = match freshness {
            Some(freshness) => addon_entry.provenance_with_freshness(freshness),
            None => addon_entry.provenance(),
        };
        let tier = item_match(query, &addon_entry.item);
        if let Some(&index) = by_id.get(&addon_entry.item.id) {
            let slot = &mut slots[index];
            push_provenance(&mut slot.entry.provenance, provenance);
            // CS-6: tier is the max over all copies. This copy
            // supplies the display item only when it matches
            // better than every copy so far, or ties the library
            // copy (addon copy is fresher); a weaker alias copy
            // leaves tier and display untouched.
            if tier > slot.entry.title_match
                || (tier == slot.entry.title_match && !slot.display_is_addon)
            {
                slot.entry.title_match = tier;
                slot.entry.item = addon_entry.item.clone();
                slot.display_is_addon = true;
            }
            // Details route: best-matching addon copy, first on tie.
            if slot.best_addon_tier.is_none_or(|best| tier > best) {
                slot.best_addon_tier = Some(tier);
                slot.entry.catalog_entry = Some(addon_entry);
            }
            continue;
        }
        by_id.insert(addon_entry.item.id.clone(), slots.len());
        slots.push(Slot {
            first_seen: seen,
            display_is_addon: true,
            best_addon_tier: Some(tier),
            entry: MergedSearchEntry {
                title_match: tier,
                item: addon_entry.item.clone(),
                in_library: false,
                provenance: vec![provenance],
                catalog_entry: Some(addon_entry),
            },
        });
        seen += 1;
    }

    slots.sort_by(|a, b| {
        b.entry
            .title_match
            .cmp(&a.entry.title_match)
            .then(b.entry.in_library.cmp(&a.entry.in_library))
            .then(a.first_seen.cmp(&b.first_seen))
    });
    let entries: Vec<MergedSearchEntry> = slots.into_iter().map(|slot| slot.entry).collect();
    let failed_catalogs: usize = failures.iter().map(|f| f.affected_catalogs).sum();
    // S-4 outcome: exact when row counts are known; on the legacy
    // path only entries+failures prove Partial, the rest is
    // honestly Unknown rather than a guessed Empty/TotalFailure.
    let outcome = match (queried_catalogs, succeeded_catalogs) {
        (Some(0), _) => SearchOutcome::NoSearchableCatalogs,
        (Some(_), Some(0)) => SearchOutcome::TotalFailure,
        (Some(_), Some(_)) if !failures.is_empty() => SearchOutcome::Partial,
        (Some(_), Some(_)) if entries.is_empty() => SearchOutcome::Empty,
        (Some(_), Some(_)) => SearchOutcome::Complete,
        _ if !failures.is_empty() && !entries.is_empty() => SearchOutcome::Partial,
        _ => SearchOutcome::Unknown,
    };
    MergedSearchResults {
        errors: failures
            .iter()
            .map(SearchFailure::to_catalog_error)
            .collect(),
        entries,
        failures,
        outcome,
        queried_catalogs,
        succeeded_catalogs,
        failed_catalogs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighthouse_core::MediaKind;

    fn item(imdb: &str, title: &str) -> MediaItem {
        MediaItem::new(MediaId::imdb(imdb).unwrap(), MediaKind::Movie, title)
    }

    fn entry(addon: &str, imdb: &str, title: &str) -> CatalogEntry {
        CatalogEntry {
            addon_id: addon.to_owned(),
            addon_name: addon.to_owned(),
            catalog_kind: "movie".into(),
            catalog_id: "search".into(),
            addon_kind: "movie".into(),
            external_id: imdb.to_owned(),
            item: item(imdb, title),
        }
    }

    #[test]
    fn title_match_tiers() {
        assert_eq!(
            title_match("matrix", "The Matrix"),
            TitleMatch::WordPrefixes
        );
        assert_eq!(title_match("The Matrix", "the matrix!"), TitleMatch::Exact);
        assert_eq!(
            title_match("mat", "Matrix Reloaded"),
            TitleMatch::MidWordTitlePrefix
        );
        assert_eq!(
            title_match("matrix", "Matrix Reloaded"),
            TitleMatch::TitlePrefix
        );
        assert_eq!(
            title_match("matrix reloaded", "The Matrix Reloaded"),
            TitleMatch::WordPrefixes
        );
        assert_eq!(
            title_match("atrix relo", "The Matrix Reloaded"),
            TitleMatch::Substring
        );
        assert_eq!(
            title_match("eloaded atrix", "The Matrix Reloaded"),
            TitleMatch::AllTokens
        );
        assert_eq!(title_match("matrix", "Speed"), TitleMatch::NoMatch);
        assert_eq!(title_match("  ", "Speed"), TitleMatch::NoMatch);
        // Punctuation/case do not defeat matching.
        assert_eq!(
            title_match("spider-man", "Spider-Man: Homecoming"),
            TitleMatch::TitlePrefix
        );
    }

    #[test]
    fn ranking_is_deterministic_and_stable_within_tier() {
        let mut entries = vec![
            entry("a", "tt0000001", "Speed"),
            entry("a", "tt0000002", "The Matrix Reloaded"),
            entry("b", "tt0000003", "Matrix"),
            entry("b", "tt0000004", "The Matrix Revolutions"),
        ];
        rank_search_entries("matrix", &mut entries);
        let titles: Vec<&str> = entries.iter().map(|e| e.item.title.as_str()).collect();
        // Exact first; the two WordPrefixes keep input order; the
        // unmatched addon result is kept, last.
        assert_eq!(
            titles,
            [
                "Matrix",
                "The Matrix Reloaded",
                "The Matrix Revolutions",
                "Speed"
            ]
        );
    }

    #[test]
    fn merge_keeps_library_first_and_all_provenance() {
        let local = vec![item("tt0000001", "Matrix"), item("tt0000009", "Unrelated")];
        let remote = vec![
            entry("b", "tt0000002", "Matrix Reloaded"),
            entry("a", "tt0000001", "Matrix"),
            entry("b", "tt0000001", "Matrix"),
            entry("a", "tt0000003", "Speed"),
        ];
        let merged = merge_search_results("matrix", local, remote, Vec::new());
        let ids: Vec<String> = merged
            .entries
            .iter()
            .map(|e| e.item.id.to_string())
            .collect();
        // Exact+library first, then prefix, then unmatched; the
        // unmatched library item is not shown.
        assert_eq!(ids, ["imdb:tt0000001", "imdb:tt0000002", "imdb:tt0000003"]);
        let first = &merged.entries[0];
        assert!(first.in_library);
        assert!(first.catalog_entry.is_some(), "details route from addon");
        // Library + both addons retained as provenance.
        assert_eq!(first.provenance.len(), 3);
        assert!(matches!(
            first.provenance[0].source,
            MetadataSource::LocalLibrary
        ));
        assert!(!merged.entries[1].in_library);
    }

    #[test]
    fn merge_library_only_result_has_no_details_route() {
        let merged = merge_search_results(
            "matrix",
            vec![item("tt0000001", "Matrix")],
            Vec::new(),
            Vec::new(),
        );
        assert_eq!(merged.entries.len(), 1);
        assert!(merged.entries[0].in_library);
        assert!(merged.entries[0].catalog_entry.is_none());
    }

    #[test]
    fn genre_normalization_drops_placeholders_and_dupes() {
        assert_eq!(
            normalize_genres(vec![
                " Drama ".into(),
                "drama".into(),
                "Unknown".into(),
                "N/A".into(),
                "".into(),
                "Sci-Fi".into(),
            ]),
            ["Drama", "Sci-Fi"]
        );
        assert!(normalize_genres(vec!["unknown".into()]).is_empty());
        let many: Vec<String> = (0..100).map(|i| format!("Genre{i}")).collect();
        assert_eq!(normalize_genres(many).len(), MAX_GENRES_PER_ITEM);
    }

    #[test]
    fn genre_coverage_distinguishes_declared_from_present() {
        let mut with = entry("a", "tt0000001", "One");
        with.item.genres = vec!["Drama".into()];
        let without = entry("a", "tt0000002", "Two");
        let row = CatalogRow {
            addon_id: "a".into(),
            addon_name: "A".into(),
            catalog_kind: "movie".into(),
            catalog_id: "top".into(),
            catalog_name: "Top".into(),
            entries: vec![with, without],
            error: None,
            from_cache: false,
            skip: 0,
            next_skip: None,
            extra: vec![lighthouse_addon::CatalogExtraDef {
                name: "genre".into(),
                is_required: false,
                options: Some(vec!["Drama".into(), "Comedy".into()]),
                options_limit: None,
            }],
        };
        let coverage = row.genre_coverage();
        assert_eq!(
            coverage.declared.as_deref(),
            Some(["Drama".to_owned(), "Comedy".to_owned()].as_slice())
        );
        assert_eq!(coverage.present, ["Drama"]);
        assert_eq!(coverage.entries_with_genres, 1);
        assert_eq!(coverage.entries_without_genres, 1);
        assert!(!coverage.is_complete_for_page());
    }

    fn row(
        entries: Vec<CatalogEntry>,
        extra: Vec<lighthouse_addon::CatalogExtraDef>,
    ) -> CatalogRow {
        CatalogRow {
            addon_id: "a".into(),
            addon_name: "A".into(),
            catalog_kind: "movie".into(),
            catalog_id: "top".into(),
            catalog_name: "Top".into(),
            entries,
            error: None,
            from_cache: false,
            skip: 0,
            next_skip: None,
            extra,
        }
    }

    fn genre_extra(name: &str, options: Option<Vec<String>>) -> lighthouse_addon::CatalogExtraDef {
        lighthouse_addon::CatalogExtraDef {
            name: name.into(),
            is_required: false,
            options,
            options_limit: None,
        }
    }

    #[test]
    fn merge_library_exact_not_demoted_by_addon_alias() {
        // CS-6: tier is the max over all copies, library included;
        // a weaker addon alias must not demote or rename the slot.
        let merged = merge_search_results(
            "matrix",
            vec![item("tt0000001", "Matrix")],
            vec![
                entry("a", "tt0000001", "Speed"),
                entry("a", "tt0000002", "Matrix Reloaded"),
            ],
            Vec::new(),
        );
        let ids: Vec<String> = merged
            .entries
            .iter()
            .map(|e| e.item.id.to_string())
            .collect();
        assert_eq!(ids, ["imdb:tt0000001", "imdb:tt0000002"]);
        let first = &merged.entries[0];
        assert_eq!(first.title_match, TitleMatch::Exact);
        assert_eq!(first.item.title, "Matrix");
        assert!(first.in_library);
        // The only addon copy still supplies the details route.
        assert_eq!(
            first.catalog_entry.as_ref().map(|e| e.addon_id.as_str()),
            Some("a")
        );
    }

    #[test]
    fn merge_later_addon_exact_wins_tier_display_and_details() {
        // CS-6, addon-only: a later exact copy beats an earlier alias.
        let merged = merge_search_results(
            "matrix",
            Vec::new(),
            vec![
                entry("a", "tt0000001", "Speed"),
                entry("b", "tt0000001", "Matrix"),
                entry("b", "tt0000002", "Matrix Reloaded"),
            ],
            Vec::new(),
        );
        let ids: Vec<String> = merged
            .entries
            .iter()
            .map(|e| e.item.id.to_string())
            .collect();
        assert_eq!(ids, ["imdb:tt0000001", "imdb:tt0000002"]);
        let first = &merged.entries[0];
        assert_eq!(first.title_match, TitleMatch::Exact);
        assert_eq!(first.item.title, "Matrix");
        assert_eq!(
            first.catalog_entry.as_ref().map(|e| e.addon_id.as_str()),
            Some("b")
        );
        assert_eq!(first.provenance.len(), 2);
    }

    #[test]
    fn genre_coverage_renormalizes_entry_genres() {
        // CS-9: placeholders and case duplicates on directly-built
        // items must not leak into coverage.
        let mut placeholder = entry("a", "tt0000001", "One");
        placeholder.item.genres = vec!["Unknown".into()];
        let mut dupes = entry("a", "tt0000002", "Two");
        dupes.item.genres = vec!["Drama".into(), "drama".into()];
        let coverage = row(vec![placeholder, dupes], Vec::new()).genre_coverage();
        assert_eq!(coverage.present, ["Drama"]);
        assert_eq!(coverage.entries_with_genres, 1);
        assert_eq!(coverage.entries_without_genres, 1);
    }

    #[test]
    fn declared_genres_normalized_across_duplicate_extras() {
        // CS-9: placeholders dropped, case dupes merged, and a
        // duplicate/case-variant `genre` extra is not shadowed by an
        // earlier option-less one.
        let row = row(
            Vec::new(),
            vec![
                genre_extra("genre", None),
                genre_extra(
                    "Genre",
                    Some(vec![
                        "Unknown".into(),
                        "Drama".into(),
                        "drama".into(),
                        "N/A".into(),
                    ]),
                ),
                genre_extra("genre", Some(vec!["Comedy".into()])),
            ],
        );
        assert_eq!(
            row.declared_genres().as_deref(),
            Some(["Drama".to_owned(), "Comedy".to_owned()].as_slice())
        );
        assert_eq!(
            row.genre_coverage().declared.as_deref(),
            row.declared_genres().as_deref()
        );
    }

    #[test]
    fn normalize_genres_unicode_case_whitespace_and_placeholder_punct() {
        assert_eq!(
            normalize_genres(vec![
                "CAFÉ".into(),
                "café".into(),
                "Sci  Fi".into(),
                "Sci Fi".into(),
                "Unknown.".into(),
            ]),
            ["CAFÉ", "Sci Fi"]
        );
    }

    #[test]
    fn title_match_folds_latin_diacritics() {
        assert_eq!(title_match("amelie", "Amélie"), TitleMatch::Exact);
        assert_eq!(title_match("cafe", "Café"), TitleMatch::Exact);
        // Decomposed form (combining accent) folds too.
        assert_eq!(title_match("amelie", "Ame\u{301}lie"), TitleMatch::Exact);
        assert_eq!(title_match("resume", "Résumé"), TitleMatch::Exact);
        assert_eq!(title_match("strasse", "Straße"), TitleMatch::Exact);
    }

    #[test]
    fn title_match_folds_arabic_variants() {
        // S-2 shared core folding: harakat/tatweel dropped, routine
        // typing variants and Arabic-Indic digits fold together.
        assert_eq!(title_match("محمد", "مُحَمَّد"), TitleMatch::Exact);
        assert_eq!(title_match("محمد", "محمــد"), TitleMatch::Exact);
        assert_eq!(title_match("ابراهيم", "إبراهيم"), TitleMatch::Exact);
        assert_eq!(title_match("مدرسه", "مدرسة"), TitleMatch::Exact);
        assert_eq!(title_match("علي", "على"), TitleMatch::Exact);
        assert_eq!(title_match("123", "١٢٣"), TitleMatch::Exact);
        // Folded query still tiers against a longer Arabic title.
        assert_eq!(
            title_match("ابراهيم", "إبراهيم في المدينة"),
            TitleMatch::TitlePrefix
        );
    }

    #[test]
    fn mid_word_prefix_ranks_below_word_boundary_prefix() {
        assert_eq!(title_match("the", "The Matrix"), TitleMatch::TitlePrefix);
        assert!(title_match("the", "Theater") < TitleMatch::TitlePrefix);
        assert!(title_match("the", "Theater") > TitleMatch::NoMatch);
        let mut entries = vec![
            entry("a", "tt0000001", "Theater"),
            entry("a", "tt0000002", "The Matrix"),
        ];
        rank_search_entries("the", &mut entries);
        assert_eq!(entries[0].item.title, "The Matrix");
    }

    #[test]
    fn bare_provenance_does_not_claim_fresh_cache() {
        // CS-11: from_cache cannot distinguish fresh from stale.
        let mut cached = row(Vec::new(), Vec::new());
        cached.from_cache = true;
        assert_eq!(cached.provenance().freshness, None);
        let live = row(Vec::new(), Vec::new());
        assert_eq!(live.provenance().freshness, Some(CacheFreshness::Live));

        let detail = DetailResult {
            addon_id: "a".into(),
            external_id: "tt0000001".into(),
            identity: lighthouse_core::MediaIdentity::new(
                MediaId::imdb("tt0000001").unwrap(),
                None,
            ),
            details: crate::MediaDetails {
                item: item("tt0000001", "Matrix"),
                episodes: Vec::new(),
            },
            playback: crate::DetailsPlaybackHints::default(),
            extras: crate::DetailExtras::default(),
            seasons: Vec::new(),
            from_cache: true,
        };
        assert_eq!(detail.provenance().freshness, None);
    }

    // ---- S-3/S-4: partial / retry / freshness search report ----

    fn search_row(addon: &str, entries: Vec<CatalogEntry>, error: Option<&str>) -> CatalogRow {
        CatalogRow {
            addon_id: addon.into(),
            addon_name: format!("Addon {addon}"),
            catalog_kind: "movie".into(),
            catalog_id: "search".into(),
            catalog_name: "Search".into(),
            entries,
            error: error.map(str::to_owned),
            from_cache: false,
            skip: 0,
            next_skip: None,
            extra: Vec::new(),
        }
    }

    #[test]
    fn search_rows_partial_failure_attribution_retryable_and_freshness() {
        // S-4: one addon answers live, one serves a stale copy, one
        // times out. The library copy dedups against the live addon
        // copy; the failure is attributed to its addon/catalog and
        // marked retryable; stale provenance survives the merge.
        let merged = merge_search_rows(
            "matrix",
            vec![item("tt0000001", "Matrix")],
            vec![
                (
                    search_row("a", vec![entry("a", "tt0000001", "Matrix")], None),
                    CacheFreshness::Live,
                ),
                (
                    search_row("c", vec![entry("c", "tt0000002", "Matrix Reloaded")], None),
                    CacheFreshness::StaleCache { fresh_until: 42 },
                ),
                (
                    search_row("b", Vec::new(), Some("no response within 15s")),
                    CacheFreshness::NotServed,
                ),
            ],
        );
        assert_eq!(merged.outcome, SearchOutcome::Partial);
        assert!(merged.is_partial());
        assert_eq!(merged.queried_catalogs, Some(3));
        assert_eq!(merged.succeeded_catalogs, Some(2));
        assert_eq!(merged.failed_catalogs, 1);
        assert!(merged.addon_answered());
        assert!(merged.retryable(), "timeout failure is retryable");
        assert_eq!(merged.failures.len(), 1);
        let failure = &merged.failures[0];
        assert_eq!(failure.addon_id, "b");
        assert_eq!(failure.addon_name, "Addon b");
        assert_eq!(failure.catalog_kind, "movie");
        assert_eq!(failure.catalog_id, "search");
        assert_eq!(failure.message, "no response within 15s");
        assert!(failure.retryable);
        assert_eq!(failure.affected_catalogs, 1);
        assert_eq!(failure.freshness, CacheFreshness::NotServed);
        // Legacy error list stays populated for existing callers.
        assert_eq!(merged.errors.len(), 1);
        assert_eq!(merged.errors[0].addon_id, "b");

        // Dedup: library + addon a are one entry, both attributed.
        assert_eq!(merged.entries.len(), 2);
        let first = &merged.entries[0];
        assert_eq!(first.item.id.to_string(), "imdb:tt0000001");
        assert!(first.in_library);
        assert_eq!(first.provenance.len(), 2);
        assert!(first
            .provenance
            .iter()
            .any(|p| p.freshness == Some(CacheFreshness::Live)));
        assert!(!first.is_stale());
        // Stale-served copy is labelled, not passed off as live.
        let stale = &merged.entries[1];
        assert!(stale.is_stale());
        assert!(merged.has_stale_results());
    }

    #[test]
    fn search_rows_total_failure_distinct_from_empty_and_library_shown() {
        // S-4: every queried catalog failed — never "showing what
        // answered", even though a library copy is still shown.
        let merged = merge_search_rows(
            "matrix",
            vec![item("tt0000001", "Matrix")],
            vec![
                (
                    search_row("a", Vec::new(), Some("connection refused")),
                    CacheFreshness::NotServed,
                ),
                (
                    search_row(
                        "b",
                        Vec::new(),
                        Some("extension has no stored manifest; reinstall it"),
                    ),
                    CacheFreshness::NotServed,
                ),
            ],
        );
        assert_eq!(merged.outcome, SearchOutcome::TotalFailure);
        assert!(!merged.addon_answered());
        assert_eq!(merged.succeeded_catalogs, Some(0));
        assert_eq!(merged.failed_catalogs, 2);
        assert_eq!(merged.entries.len(), 1, "library copy still shown");
        assert!(merged.entries[0].in_library);
        assert!(merged.entries[0].catalog_entry.is_none());
        // Per-addon retryable flags: transport yes, reinstall no;
        // the aggregate offers retry because one failure may pass.
        assert!(merged.failures[0].retryable);
        assert!(!merged.failures[1].retryable);
        assert!(merged.retryable());
    }

    #[test]
    fn search_rows_no_searchable_catalogs_distinct_from_empty() {
        // S-4: nothing was queried (no search-capable catalog) is
        // not a zero-hit search, with or without a library match.
        let with_library =
            merge_search_rows("matrix", vec![item("tt0000001", "Matrix")], Vec::new());
        assert_eq!(with_library.outcome, SearchOutcome::NoSearchableCatalogs);
        assert_eq!(with_library.queried_catalogs, Some(0));
        assert_eq!(with_library.entries.len(), 1);
        assert!(!with_library.retryable());

        let bare = merge_search_rows("matrix", Vec::new(), Vec::new());
        assert_eq!(bare.outcome, SearchOutcome::NoSearchableCatalogs);
        assert!(bare.entries.is_empty());

        // A catalog that answered with zero hits is Empty; with a
        // hit and no failures it is Complete. Neither is retryable.
        let empty = merge_search_rows(
            "matrix",
            Vec::new(),
            vec![(search_row("a", Vec::new(), None), CacheFreshness::Live)],
        );
        assert_eq!(empty.outcome, SearchOutcome::Empty);
        assert!(empty.addon_answered());
        assert!(!empty.retryable());
        let complete = merge_search_rows(
            "matrix",
            Vec::new(),
            vec![(
                search_row("a", vec![entry("a", "tt0000001", "Matrix")], None),
                CacheFreshness::FreshCache,
            )],
        );
        assert_eq!(complete.outcome, SearchOutcome::Complete);
        assert_eq!(
            complete.entries[0].provenance[0].freshness,
            Some(CacheFreshness::FreshCache)
        );
        assert!(!complete.has_stale_results());
    }

    #[test]
    fn search_rows_over_cap_summary_counts_every_unqueried_catalog() {
        // S-4: the over-cap summary row stands for N catalogs; the
        // failed/queried counts must say N, not 1, and retrying the
        // identical fan-out cannot help.
        let merged = merge_search_rows(
            "matrix",
            Vec::new(),
            vec![
                (
                    search_row("a", vec![entry("a", "tt0000001", "Matrix")], None),
                    CacheFreshness::Live,
                ),
                (
                    search_row(
                        "b",
                        Vec::new(),
                        Some(
                            "7 catalog(s) not queried: catalog fan-out cap of 256 planned jobs reached",
                        ),
                    ),
                    CacheFreshness::NotServed,
                ),
            ],
        );
        assert_eq!(merged.outcome, SearchOutcome::Partial);
        assert_eq!(merged.failures[0].affected_catalogs, 7);
        assert!(!merged.failures[0].retryable);
        assert_eq!(merged.failed_catalogs, 7);
        assert_eq!(merged.queried_catalogs, Some(8));
        assert_eq!(merged.succeeded_catalogs, Some(1));
        assert!(!merged.retryable());
    }

    #[test]
    fn search_rows_duplicate_source_provenance_collapses_to_freshest() {
        // Same title, same addon/catalog served stale then live
        // (duplicate rows) plus another addon: one entry, one
        // provenance record per source, freshest label kept.
        let merged = merge_search_rows(
            "matrix",
            Vec::new(),
            vec![
                (
                    search_row("a", vec![entry("a", "tt0000001", "Matrix")], None),
                    CacheFreshness::StaleCache { fresh_until: 42 },
                ),
                (
                    search_row("a", vec![entry("a", "tt0000001", "Matrix")], None),
                    CacheFreshness::Live,
                ),
                (
                    search_row("b", vec![entry("b", "tt0000001", "Matrix")], None),
                    CacheFreshness::FreshCache,
                ),
            ],
        );
        assert_eq!(merged.entries.len(), 1);
        assert_eq!(merged.entries[0].provenance.len(), 2);
        assert!(!merged.entries[0].is_stale());
        assert!(!merged.has_stale_results());
    }

    #[test]
    fn legacy_merge_carries_failures_but_outcome_unknown_without_rows() {
        // The entries+errors API cannot prove how many catalogs
        // were queried or answered empty, so completeness is
        // Unknown — except entries+failures, which is provably
        // Partial. Attribution/retryable still ride along.
        let error = CatalogError {
            addon_id: "b".into(),
            addon_name: "Addon b".into(),
            catalog_kind: "movie".into(),
            catalog_id: "search".into(),
            catalog_name: "Search".into(),
            message: "no response within 15s".into(),
        };
        let partial = merge_search_results(
            "matrix",
            vec![item("tt0000001", "Matrix")],
            vec![entry("a", "tt0000001", "Matrix")],
            vec![error.clone()],
        );
        assert_eq!(partial.outcome, SearchOutcome::Partial);
        assert_eq!(partial.queried_catalogs, None);
        assert_eq!(partial.succeeded_catalogs, None);
        assert_eq!(partial.failed_catalogs, 1);
        assert_eq!(partial.failures.len(), 1);
        assert_eq!(partial.failures[0].addon_id, "b");
        assert!(partial.failures[0].retryable);
        assert!(partial.retryable());
        assert_eq!(partial.entries.len(), 1, "library/addon deduped");

        let failed_only = merge_search_results("matrix", Vec::new(), Vec::new(), vec![error]);
        assert_eq!(failed_only.outcome, SearchOutcome::Unknown);
        assert!(failed_only.retryable());
    }

    // ---- C-1: catalog load-more over the service merge ----

    fn paged_row(
        addon: &str,
        catalog: &str,
        ids: &[&str],
        skip: u32,
        next_skip: Option<u32>,
    ) -> CatalogRow {
        CatalogRow {
            addon_id: addon.into(),
            addon_name: format!("Addon {addon}"),
            catalog_kind: "movie".into(),
            catalog_id: catalog.into(),
            catalog_name: format!("Catalog {catalog}"),
            entries: ids
                .iter()
                .map(|id| {
                    let mut e = entry(addon, id, &format!("Film {id}"));
                    e.catalog_id = catalog.into();
                    e
                })
                .collect(),
            error: None,
            from_cache: false,
            skip,
            next_skip,
            extra: Vec::new(),
        }
    }

    fn paged_error(addon: &str, catalog: &str, skip: u32, message: &str) -> CatalogRow {
        let mut row = paged_row(addon, catalog, &[], skip, None);
        row.error = Some(message.into());
        row
    }

    fn page(rows: Vec<CatalogRow>) -> crate::service::CatalogPage {
        crate::service::CatalogPage { rows }
    }

    #[test]
    fn pagination_snapshot_offset_has_more_total_per_catalog() {
        let mut accumulated = paged_row("a", "top", &["tt0000001", "tt0000002"], 0, Some(2));
        let exhausted = paged_row("b", "top", &["tt0000003"], 0, None);
        // A lone page fetched mid-catalog proves no total.
        let mid_catalog = paged_row("c", "top", &["tt0000004"], 40, None);
        let failed = paged_error("d", "top", 0, "connection refused");

        let snapshot = accumulated.pagination();
        assert_eq!(snapshot.addon_id, "a");
        assert_eq!(snapshot.catalog_id, "top");
        assert_eq!(snapshot.start_offset, 0);
        assert_eq!(snapshot.next_offset, Some(2));
        assert!(snapshot.has_more);
        assert_eq!(snapshot.loaded, 2);
        assert_eq!(snapshot.total, None, "protocol has no total");
        assert_eq!(snapshot.failure, None);

        assert_eq!(exhausted.pagination().total, Some(1));
        assert!(!exhausted.pagination().has_more);
        assert_eq!(mid_catalog.pagination().start_offset, 40);
        assert_eq!(mid_catalog.pagination().total, None);
        let failed_snapshot = failed.pagination();
        assert_eq!(failed_snapshot.total, None);
        assert!(!failed_snapshot.has_more);
        assert_eq!(
            failed_snapshot
                .failure
                .as_ref()
                .map(|f| f.addon_id.as_str()),
            Some("d")
        );

        // Page snapshot keeps row order, one entry per catalog.
        let snapshots = page(vec![accumulated.clone(), exhausted]).pagination();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].next_offset, Some(2));
        assert_eq!(snapshots[1].total, Some(1));
        // Snapshot is a copy: mutating the row does not rewrite it.
        accumulated.next_skip = None;
        assert_eq!(snapshots[0].next_offset, Some(2));
    }

    #[test]
    fn load_more_dedups_across_pages_then_empty_page_proves_total() {
        let mut accumulated = page(vec![paged_row(
            "a",
            "top",
            &["tt0000001", "tt0000002"],
            0,
            Some(2),
        )]);
        // Overlap with page 1 plus a within-page repeat; the first
        // copy of tt0000002 (page 1) wins.
        let mut next = paged_row(
            "a",
            "top",
            &["tt0000002", "tt0000003", "tt0000003", "tt0000004"],
            2,
            Some(6),
        );
        next.entries[0].item.title = "Duplicate Copy".into();
        let report = accumulated.load_more(page(vec![next]));
        assert_eq!(report.outcome, LoadMoreOutcome::Complete);
        assert_eq!(report.added, 2);
        assert_eq!(report.duplicates, 2);
        assert_eq!(report.succeeded_catalogs, 1);
        assert_eq!(report.failed_catalogs, 0);
        assert!(report.failures.is_empty());
        assert!(report.rejections.is_empty());
        assert!(report.has_more());
        assert_eq!(report.total(), None);
        let catalog = &report.catalogs[0];
        assert_eq!(catalog.status, LoadMoreStatus::Advanced);
        assert_eq!(catalog.added, 2);
        assert_eq!(catalog.duplicates, 2);
        assert_eq!(catalog.attempted_offset, Some(2));
        assert_eq!(catalog.pagination.next_offset, Some(6));
        assert_eq!(catalog.pagination.loaded, 4);
        let ids: Vec<&str> = accumulated.rows[0]
            .entries
            .iter()
            .map(|e| e.external_id.as_str())
            .collect();
        assert_eq!(ids, ["tt0000001", "tt0000002", "tt0000003", "tt0000004"]);
        assert_eq!(accumulated.rows[0].entries[1].item.title, "Film tt0000002");

        // Empty page at the expected offset terminates and proves
        // the accumulated total.
        let report = accumulated.load_more(page(vec![paged_row("a", "top", &[], 6, None)]));
        assert_eq!(report.outcome, LoadMoreOutcome::Complete);
        assert_eq!(report.added, 0);
        assert_eq!(report.catalogs[0].status, LoadMoreStatus::Exhausted);
        assert!(!report.has_more());
        assert_eq!(report.total(), Some(4));
        assert_eq!(report.catalogs[0].pagination.total, Some(4));
        assert_eq!(report.catalogs[0].pagination.next_offset, None);
    }

    #[test]
    fn load_more_all_duplicate_page_terminates_skip_ignoring_addon() {
        let mut accumulated = page(vec![paged_row(
            "a",
            "top",
            &["tt0000001", "tt0000002"],
            0,
            Some(2),
        )]);
        let report = accumulated.load_more(page(vec![paged_row(
            "a",
            "top",
            &["tt0000001", "tt0000002"],
            2,
            Some(4),
        )]));
        assert_eq!(report.added, 0);
        assert_eq!(report.duplicates, 2);
        assert_eq!(report.catalogs[0].status, LoadMoreStatus::Exhausted);
        assert!(!accumulated.rows[0].has_more(), "no duplicate loop");
        assert_eq!(report.total(), Some(2));
    }

    #[test]
    fn load_more_partial_failure_attributed_and_offset_retryable() {
        let mut accumulated = page(vec![
            paged_row("a", "top", &["tt0000001"], 0, Some(1)),
            paged_row("b", "top", &["tt0000002"], 0, Some(1)),
            paged_row("c", "top", &["tt0000003"], 0, None),
        ]);
        let report = accumulated.load_more(page(vec![
            paged_row("a", "top", &["tt0000004"], 1, Some(2)),
            paged_error("b", "top", 1, "no response within 15s"),
            // c absent: not attempted this round.
        ]));
        assert_eq!(report.outcome, LoadMoreOutcome::Partial);
        assert!(report.is_partial());
        assert_eq!(report.added, 1);
        assert_eq!(report.attempted_catalogs, 2);
        assert_eq!(report.succeeded_catalogs, 1);
        assert_eq!(report.failed_catalogs, 1);
        assert!(report.retryable());
        assert_eq!(report.failures.len(), 1);
        let failure = &report.failures[0];
        assert_eq!(failure.addon_id, "b");
        assert_eq!(failure.addon_name, "Addon b");
        assert_eq!(failure.catalog_kind, "movie");
        assert_eq!(failure.catalog_id, "top");
        assert_eq!(failure.message, "no response within 15s");
        assert!(failure.retryable);
        assert_eq!(failure.freshness, CacheFreshness::NotServed);

        assert_eq!(report.catalogs[0].status, LoadMoreStatus::Advanced);
        assert_eq!(report.catalogs[0].pagination.next_offset, Some(2));
        let failed = &report.catalogs[1];
        assert_eq!(failed.status, LoadMoreStatus::Failed);
        assert_eq!(failed.failure.as_ref(), Some(failure));
        assert_eq!(failed.attempted_offset, Some(1));
        // Entries and the failed offset survive for retry.
        assert_eq!(failed.pagination.loaded, 1);
        assert_eq!(failed.pagination.next_offset, Some(1));
        assert!(failed.pagination.has_more);
        assert_eq!(failed.pagination.total, None);
        assert_eq!(accumulated.rows[1].entries.len(), 1);
        assert!(accumulated.rows[1].error.is_none());
        assert_eq!(report.catalogs[2].status, LoadMoreStatus::NotAttempted);
        assert_eq!(report.catalogs[2].pagination.total, Some(1));
        assert_eq!(report.total(), None, "b unproven, so no page total");

        // Retrying the same offset for b now succeeds.
        let retry =
            accumulated.load_more(page(vec![paged_row("b", "top", &["tt0000005"], 1, None)]));
        assert_eq!(retry.outcome, LoadMoreOutcome::Complete);
        assert_eq!(retry.catalogs[1].status, LoadMoreStatus::Exhausted);
        assert_eq!(retry.catalogs[1].pagination.total, Some(2));
    }

    #[test]
    fn load_more_total_failure_preserves_everything() {
        let mut accumulated = page(vec![
            paged_row("a", "top", &["tt0000001"], 0, Some(1)),
            paged_row("b", "top", &["tt0000002"], 0, Some(1)),
        ]);
        let report = accumulated.load_more(page(vec![
            paged_error("a", "top", 1, "connection refused"),
            paged_error(
                "b",
                "top",
                1,
                "extension has no stored manifest; reinstall it",
            ),
        ]));
        assert_eq!(report.outcome, LoadMoreOutcome::TotalFailure);
        assert!(!report.is_partial());
        assert_eq!(report.added, 0);
        assert_eq!(report.failed_catalogs, 2);
        assert_eq!(report.succeeded_catalogs, 0);
        // One failure may pass on retry, the other cannot.
        assert!(report.failures[0].retryable);
        assert!(!report.failures[1].retryable);
        assert!(report.retryable());
        for (index, row) in accumulated.rows.iter().enumerate() {
            assert_eq!(row.entries.len(), 1, "row {index} preserved");
            assert_eq!(row.next_skip, Some(1), "row {index} offset preserved");
            assert_eq!(report.catalogs[index].status, LoadMoreStatus::Failed);
        }
    }

    #[test]
    fn load_more_rejects_wrong_offset_unmatched_and_replay_after_exhaustion() {
        let mut accumulated = page(vec![paged_row(
            "a",
            "top",
            &["tt0000001", "tt0000002"],
            0,
            Some(2),
        )]);
        // Global-skip fan-out shape: a page fetched for another
        // catalog's offset, plus a catalog not in the accumulated
        // page. Neither merges, neither is an addon failure.
        let report = accumulated.load_more(page(vec![
            paged_row("a", "top", &["tt0000009"], 40, Some(41)),
            paged_error("z", "top", 40, "connection refused"),
        ]));
        assert_eq!(report.outcome, LoadMoreOutcome::NothingMerged);
        assert_eq!(report.added, 0);
        assert_eq!(report.attempted_catalogs, 0);
        assert!(report.failures.is_empty(), "rejections are not failures");
        assert_eq!(report.rejections.len(), 2);
        assert_eq!(
            report.rejections[0].reason,
            LoadMoreRejectionReason::OffsetMismatch
        );
        assert_eq!(report.rejections[0].addon_id, "a");
        assert_eq!(report.rejections[0].expected_offset, Some(2));
        assert_eq!(report.rejections[0].attempted_offset, 40);
        assert_eq!(
            report.rejections[1].reason,
            LoadMoreRejectionReason::UnknownCatalog
        );
        assert_eq!(report.rejections[1].addon_id, "z");
        assert_eq!(
            report.rejections[1].message.as_deref(),
            Some("connection refused")
        );
        assert_eq!(report.catalogs[0].status, LoadMoreStatus::OffsetMismatch);
        assert_eq!(accumulated.rows[0].entries.len(), 2);
        assert_eq!(accumulated.rows[0].next_skip, Some(2));

        // The correct offset still merges afterwards, exhausts,
        // and a later replay cannot resurrect the catalog.
        let report = accumulated.load_more(page(vec![paged_row("a", "top", &[], 2, None)]));
        assert_eq!(report.total(), Some(2));
        let replay = accumulated.load_more(page(vec![paged_row(
            "a",
            "top",
            &["tt0000009"],
            2,
            Some(3),
        )]));
        assert_eq!(replay.outcome, LoadMoreOutcome::NothingMerged);
        assert_eq!(replay.rejections[0].expected_offset, None);
        assert_eq!(accumulated.rows[0].entries.len(), 2);
        assert_eq!(replay.total(), Some(2), "proven total survives replay");
    }

    #[test]
    fn load_more_empty_next_page_attempts_nothing() {
        let mut accumulated = page(vec![paged_row("a", "top", &["tt0000001"], 0, Some(1))]);
        let report = accumulated.load_more(page(Vec::new()));
        assert_eq!(report.outcome, LoadMoreOutcome::NothingMerged);
        assert_eq!(report.attempted_catalogs, 0);
        assert_eq!(report.catalogs[0].status, LoadMoreStatus::NotAttempted);
        assert!(report.has_more(), "snapshot still advertises next page");
        assert_eq!(report.catalogs[0].pagination.next_offset, Some(1));
    }

    #[test]
    fn load_more_chained_pages_success_then_failure_is_partial() {
        // Two pages for one catalog in a single call, offsets
        // chaining: the first merges, the second fails at its
        // offset, which stays retryable.
        let mut accumulated = page(vec![paged_row("a", "top", &["tt0000001"], 0, Some(1))]);
        let report = accumulated.load_more(page(vec![
            paged_row("a", "top", &["tt0000002"], 1, Some(2)),
            paged_error("a", "top", 2, "connection refused"),
        ]));
        assert_eq!(report.outcome, LoadMoreOutcome::Partial);
        assert_eq!(report.added, 1);
        assert_eq!(report.attempted_catalogs, 1);
        assert_eq!(report.succeeded_catalogs, 1);
        assert_eq!(report.failed_catalogs, 1);
        let catalog = &report.catalogs[0];
        assert_eq!(catalog.status, LoadMoreStatus::PartialFailure);
        assert_eq!(catalog.added, 1);
        assert_eq!(catalog.attempted_offset, Some(2));
        assert_eq!(catalog.pagination.loaded, 2);
        assert_eq!(catalog.pagination.next_offset, Some(2));
        assert!(catalog.failure.is_some());
    }

    #[test]
    fn row_load_more_mismatched_catalog_and_failure_preserve_row() {
        let mut row = paged_row("a", "top", &["tt0000001"], 0, Some(1));
        let mismatched = row.load_more(paged_row("b", "top", &["tt0000002"], 1, Some(2)));
        assert_eq!(mismatched.status, LoadMoreStatus::MismatchedCatalog);
        assert_eq!(mismatched.added, 0);
        assert_eq!(
            mismatched.rejection.as_ref().map(|r| r.reason),
            Some(LoadMoreRejectionReason::DifferentCatalog)
        );
        assert_eq!(row.entries.len(), 1);
        assert_eq!(row.next_skip, Some(1));

        let failed = row.load_more(paged_error("a", "top", 1, "connection refused"));
        assert_eq!(failed.status, LoadMoreStatus::Failed);
        assert_eq!(
            failed.failure.as_ref().map(|f| f.addon_id.as_str()),
            Some("a")
        );
        assert_eq!(failed.pagination.next_offset, Some(1));
        assert_eq!(row.entries.len(), 1);

        let advanced = row.load_more(paged_row("a", "top", &["tt0000002"], 1, None));
        assert_eq!(advanced.status, LoadMoreStatus::Exhausted);
        assert_eq!(advanced.pagination.total, Some(2));
        assert_eq!(row.entries.len(), 2);
    }
}
