//! App-adoption wiring (Team 21, P1-4/5/6): the backend/app-logic
//! layer between the service APIs the app never called — catalog
//! pagination, `streams_partial` + `group_streams`,
//! `search_with_library`, `details_by_id` recovery — and the
//! design-owned `cinema-app` UI that will call them.
//!
//! Everything here is deliberately UI-free: state machines and
//! merges the shell would otherwise re-implement (and get subtly
//! wrong) inside GPUI handlers — double-click load-more races,
//! refresh-vs-load-more generation races, a late stream round
//! reordering painted rows or losing confirmed-local gate bases,
//! library-only search hits with no details route, and a
//! library-only series whose addon route must be re-derived from
//! its [`MediaId`] because no tile source survived.
//!
//! Honesty rules, inherited from the layers below:
//! - Pagination `has_more` stays a candidate, never a total.
//! - A partial stream merge never reorders the frozen (painted)
//!   prefix and never switches an already-earned recommendation.
//! - Search/detail results keep their outcome, failures and
//!   freshness; library-only results are never dressed up as
//!   addon-fetchable when no candidate addon exists.
//! - Details recovery only asks enabled addons that declare
//!   `meta` for the kind/id, sequentially, capped, and stops at
//!   the first success. Locally persisted episodes are a separate
//!   read ([`local_details`]) so the UI can paint them instantly
//!   and keep them if recovery fails.

use std::collections::{HashMap, HashSet};
use std::fmt;

use lighthouse_core::{MediaItem, MediaKind, Profile, Season};

use crate::addon::provider_namespace;
use crate::discovery::{
    CacheFreshness, CatalogLoadMore, CatalogPagination, LoadMoreOutcome, LoadMoreReport,
    LoadMoreStatus, MergedSearchResults, SearchFailure, SearchOutcome,
};
use crate::selection::{
    group_streams, merge_late_streams, recommend, DedupTier, RecommendedPick, StreamOrigin,
    StreamPreferences,
};
use crate::service::{
    CatalogEntry, CatalogPage, CatalogPageReport, CatalogQuery, CatalogRow, DetailReport,
    MetadataService, ServiceError,
};
use crate::streams::{AddonQueryOutcome, ResolvedStream, StreamResolution};
use crate::MediaDetails;

// ---- Catalog pagination (P1-4) ---------------------------------------------

/// Identity of one addon catalog: the key pagination, load-more
/// tickets and rail state are addressed by. Matches the row-id
/// shape the app already renders (`addon:kind:id`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CatalogKey {
    pub addon_id: String,
    pub catalog_kind: String,
    pub catalog_id: String,
}

impl CatalogKey {
    pub fn of_row(row: &CatalogRow) -> Self {
        Self {
            addon_id: row.addon_id.clone(),
            catalog_kind: row.catalog_kind.clone(),
            catalog_id: row.catalog_id.clone(),
        }
    }

    /// Stable rail id, identical to the app's existing format.
    pub fn row_id(&self) -> String {
        format!(
            "{}:{}:{}",
            self.addon_id, self.catalog_kind, self.catalog_id
        )
    }

    fn matches(&self, row: &CatalogRow) -> bool {
        self.addon_id == row.addon_id
            && self.catalog_kind == row.catalog_kind
            && self.catalog_id == row.catalog_id
    }
}

/// One in-flight load-more fetch. Issued by
/// [`CatalogPager::begin_load_more`]; the shell runs
/// `service.catalogs_report(&ticket.query)` in the background and
/// hands the ticket back to `finish_load_more` (or
/// `cancel_load_more` when the fetch itself errors). A ticket from
/// before a refresh/reset is stale and finishes as `None`, so a
/// slow page can never land on a newer browse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadMoreTicket {
    pub key: CatalogKey,
    /// Offset this ticket fetches (the row's `next_skip` at issue).
    pub offset: u32,
    pub query: CatalogQuery,
    generation: u64,
}

/// Accumulated browse state for pagination: the base query, the
/// merged page, per-row freshness aligned with `page.rows`, and
/// the in-flight load-more guard.
///
/// The shell owns one pager per browse surface, replaces it via
/// [`Self::reset`] on refresh/search/genre change, and renders
/// from [`Self::page`] / [`Self::pagination`]. Rendering must not
/// discard the pager after mapping tiles — that discard is
/// exactly why browse was one page deep (P1-4): `next_skip`,
/// declared extras and freshness live here, not on tiles.
///
/// Fetch shape: `ticket.query` is the base query at the target
/// offset, targeted at exactly the ticket's catalog
/// ([`CatalogQuery::only`], Team 21 §1b), so a load-more fetch
/// is one planned job. [`Self::finish_load_more`] still merges
/// *only* the ticket's row and ignores anything else in the
/// fetched page, so even a hand-built untargeted report can
/// never advance or terminate another rail as a side effect.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogPager {
    query: CatalogQuery,
    page: CatalogPage,
    freshness: Vec<CacheFreshness>,
    in_flight: HashSet<CatalogKey>,
    generation: u64,
}

impl CatalogPager {
    pub fn new(query: CatalogQuery, report: CatalogPageReport) -> Self {
        // Generations are unique across pager *instances*, not
        // just across resets of one instance: the shell may drop
        // a pager (empty/disabled/backend-down) and install a
        // fresh one while a ticket from the dropped pager is
        // still in flight, and that ticket must finish/cancel as
        // stale against the new pager instead of colliding with
        // a same-key ticket it issues.
        let mut pager = Self {
            query,
            page: CatalogPage::default(),
            freshness: Vec::new(),
            in_flight: HashSet::new(),
            generation: Self::next_generation(),
        };
        pager.install(report);
        pager
    }

    /// Replace the accumulated page (refresh, new search/genre).
    /// Bumps the generation: every outstanding ticket goes stale.
    fn next_generation() -> u64 {
        static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    pub fn reset(&mut self, query: CatalogQuery, report: CatalogPageReport) {
        self.query = query;
        // Fresh globally-unique generation, not `+1`: another pager
        // instance may hold that value and its tickets must not
        // become current here (or vice versa).
        self.generation = Self::next_generation();
        self.in_flight.clear();
        self.install(report);
    }

    fn install(&mut self, report: CatalogPageReport) {
        self.freshness = report.freshness;
        // Defensive alignment: `catalogs_report` guarantees one
        // freshness per row; a hand-built report must not panic
        // or mislabel rows by shifting.
        self.freshness
            .resize(report.page.rows.len(), CacheFreshness::NotServed);
        self.page = report.page;
    }

    pub fn query(&self) -> &CatalogQuery {
        &self.query
    }

    pub fn page(&self) -> &CatalogPage {
        &self.page
    }

    /// Per-row freshness, aligned by index with `page().rows`.
    pub fn freshness(&self) -> &[CacheFreshness] {
        &self.freshness
    }

    pub fn pagination(&self) -> Vec<CatalogPagination> {
        self.page.pagination()
    }

    pub fn row(&self, key: &CatalogKey) -> Option<&CatalogRow> {
        self.page.rows.iter().find(|row| key.matches(row))
    }

    /// Catalogs that may have another page and are not already
    /// loading — the load-more affordance set, in row order.
    pub fn load_more_candidates(&self) -> Vec<CatalogKey> {
        self.page
            .rows
            .iter()
            .filter(|row| row.error.is_none() && row.has_more())
            .map(CatalogKey::of_row)
            .filter(|key| !self.in_flight.contains(key))
            .collect()
    }

    pub fn is_loading(&self, key: &CatalogKey) -> bool {
        self.in_flight.contains(key)
    }

    pub fn any_loading(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// Begin loading the next page of one catalog. `None` when
    /// the catalog is unknown, is an error row, has no candidate
    /// next page, or is already loading (double-click / scroll
    /// retrigger guard). The base query's kind/search/genre are
    /// preserved; only the offset advances.
    pub fn begin_load_more(&mut self, key: &CatalogKey) -> Option<LoadMoreTicket> {
        if self.in_flight.contains(key) {
            return None;
        }
        let row = self.row(key)?;
        if row.error.is_some() {
            return None;
        }
        let query = self.query.next_page(row)?;
        let offset = query.skip;
        self.in_flight.insert(key.clone());
        Some(LoadMoreTicket {
            key: key.clone(),
            offset,
            query,
            generation: self.generation,
        })
    }

    /// Abandon a ticket whose fetch errored before producing a
    /// page, so the same catalog can be retried. Returns whether
    /// the ticket was still current.
    pub fn cancel_load_more(&mut self, ticket: &LoadMoreTicket) -> bool {
        ticket.generation == self.generation && self.in_flight.remove(&ticket.key)
    }

    /// Merge a fetched page for `ticket`. Only the ticket's row
    /// merges (see type docs); its freshness updates only when
    /// that row actually merged. `None` when the ticket is stale
    /// (reset since issue, already finished/cancelled) — the
    /// fetched page is dropped whole.
    ///
    /// A fetched page with no row for the ticket's catalog (the
    /// addon was disabled/uninstalled mid-flight, or the catalog
    /// vanished from its manifest) is reported as a failed,
    /// non-retryable round: accumulated entries and the offset
    /// are preserved, never silently terminated.
    pub fn finish_load_more(
        &mut self,
        ticket: &LoadMoreTicket,
        next: CatalogPageReport,
    ) -> Option<LoadMoreReport> {
        if ticket.generation != self.generation || !self.in_flight.remove(&ticket.key) {
            return None;
        }
        let index = self
            .page
            .rows
            .iter()
            .position(|row| ticket.key.matches(row))?;
        let fetched = next
            .page
            .rows
            .into_iter()
            .zip(
                next.freshness
                    .into_iter()
                    .chain(std::iter::repeat(CacheFreshness::NotServed)),
            )
            .find(|(row, _)| ticket.key.matches(row));

        let catalog = match fetched {
            Some((row, freshness)) => {
                let result = self.page.rows[index].load_more(row);
                if result.succeeded {
                    self.freshness[index] = freshness;
                }
                result
            }
            None => {
                let row = &self.page.rows[index];
                let failure = SearchFailure {
                    addon_id: row.addon_id.clone(),
                    addon_name: row.addon_name.clone(),
                    catalog_kind: row.catalog_kind.clone(),
                    catalog_id: row.catalog_id.clone(),
                    catalog_name: row.catalog_name.clone(),
                    message: "catalog was not returned by the next-page fetch; \
                              the extension may have been disabled or updated"
                        .to_owned(),
                    retryable: false,
                    affected_catalogs: 1,
                    freshness: CacheFreshness::NotServed,
                };
                CatalogLoadMore {
                    pagination: row.pagination(),
                    status: LoadMoreStatus::Failed,
                    added: 0,
                    duplicates: 0,
                    attempted_offset: Some(ticket.offset),
                    failure: Some(failure),
                    rejection: None,
                    succeeded: false,
                    failed: true,
                }
            }
        };

        let outcome = if catalog.succeeded && catalog.failed {
            LoadMoreOutcome::Partial
        } else if catalog.failed {
            LoadMoreOutcome::TotalFailure
        } else if catalog.succeeded {
            LoadMoreOutcome::Complete
        } else {
            LoadMoreOutcome::NothingMerged
        };
        Some(LoadMoreReport {
            added: catalog.added,
            duplicates: catalog.duplicates,
            attempted_catalogs: usize::from(catalog.succeeded || catalog.failed),
            succeeded_catalogs: usize::from(catalog.succeeded),
            failed_catalogs: usize::from(catalog.failed),
            failures: catalog.failure.iter().cloned().collect(),
            rejections: catalog.rejection.iter().cloned().collect(),
            catalogs: vec![catalog],
            outcome,
        })
    }
}

// ---- Streams: grouping + partial merge (P1-5) ------------------------------

/// Why a wiring merge refused its inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WiringError {
    /// Frozen and late resolutions describe different requests;
    /// merging them would attribute one title's streams to
    /// another. Carries no IDs (they may be addon-controlled).
    MismatchedResolution,
}

impl fmt::Display for WiringError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MismatchedResolution => {
                f.write_str("stream resolutions describe different requests")
            }
        }
    }
}

impl std::error::Error for WiringError {}

/// One picker row after grouping: the representative stream plus
/// retained alternates (indices into `resolution.streams`,
/// best-first), with display names for every contributing addon.
///
/// `group_streams` alone returns addon *ids*; rendering those is
/// the vocabulary leak Team 19 flagged. Names are resolved here
/// from the streams and per-addon outcomes, representative first,
/// then the rest sorted and deduped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupedStreamRow {
    pub representative: usize,
    pub alternates: Vec<usize>,
    pub tier: DedupTier,
    pub addon_names: Vec<String>,
}

impl GroupedStreamRow {
    /// Total streams this row stands for (representative +
    /// alternates) — the "+N more sources" count.
    pub fn member_count(&self) -> usize {
        1 + self.alternates.len()
    }
}

/// Group a resolution's streams for display (exact-URL and
/// file-equivalent duplicates collapse to one row, alternates
/// retained for fallback — never discarded).
pub fn group_resolution(
    resolution: &StreamResolution,
    preferences: &StreamPreferences,
) -> Vec<GroupedStreamRow> {
    let mut name_by_id: HashMap<&str, &str> = HashMap::new();
    for outcome in &resolution.outcomes {
        name_by_id
            .entry(outcome.addon_id.as_str())
            .or_insert(outcome.addon_name.as_str());
    }
    for stream in &resolution.streams {
        name_by_id
            .entry(stream.addon_id.as_str())
            .or_insert(stream.addon_name.as_str());
    }
    group_streams(&resolution.streams, preferences)
        .into_iter()
        .map(|group| {
            let representative_name = resolution.streams[group.representative].addon_name.clone();
            let mut rest: Vec<String> = group
                .addon_ids
                .iter()
                .map(|id| {
                    name_by_id
                        .get(id.as_str())
                        .map(|name| (*name).to_owned())
                        // An id with no outcome/stream name cannot
                        // be labelled honestly; keep the id rather
                        // than inventing a name.
                        .unwrap_or_else(|| id.clone())
                })
                .filter(|name| *name != representative_name)
                .collect();
            rest.sort();
            rest.dedup();
            let mut addon_names = vec![representative_name];
            addon_names.extend(rest);
            GroupedStreamRow {
                representative: group.representative,
                alternates: group.alternates,
                tier: group.tier,
                addon_names,
            }
        })
        .collect()
}

/// Reorder a resolution's streams into painted (display) order
/// before a partial merge, so the frozen prefix the merge
/// preserves is the order the user actually saw — the service
/// rank order and the picker's preference-ranked order differ.
/// `order` must be a permutation of `0..streams.len()`;
/// anything else leaves the resolution untouched and returns
/// `false`.
pub fn reorder_streams(resolution: &mut StreamResolution, order: &[usize]) -> bool {
    if order.len() != resolution.streams.len() {
        return false;
    }
    let mut seen = vec![false; order.len()];
    for &index in order {
        if index >= order.len() || seen[index] {
            return false;
        }
        seen[index] = true;
    }
    let mut slots: Vec<Option<ResolvedStream>> = resolution.streams.drain(..).map(Some).collect();
    resolution.streams = order
        .iter()
        .map(|&index| slots[index].take().expect("permutation checked"))
        .collect();
    true
}

/// Result of folding a complete (late) resolution into the
/// frozen partial one the picker already painted.
#[derive(Debug, Clone, PartialEq)]
pub struct MergedPartialResolution {
    /// Frozen streams in painted order, then late streams ranked
    /// among themselves. Outcomes, unsupported counts and
    /// confirmed-local gate bases are the union described on
    /// [`merge_partial_resolution`].
    pub resolution: StreamResolution,
    /// Late streams appended (new rows below the frozen prefix).
    pub added: usize,
    /// Late streams dropped as exact-identity duplicates of a
    /// frozen/earlier-late stream; their addon attribution is
    /// folded into the kept stream's `also_from`.
    pub duplicates_dropped: usize,
    /// The recommendation to keep showing/playing: the frozen
    /// round's pick when it had one (index unchanged — the
    /// prefix never moves), otherwise the merged list's pick.
    /// A late stream never silently replaces an earned pick.
    pub recommended: Option<RecommendedPick>,
}

/// Normalized request-header identity, mirroring selection's
/// SEL-3 identity (case-insensitive names, trimmed values, empty
/// values ignored) without hashing: values stay in memory, are
/// never logged, and only equality is observed.
fn header_identity(stream: &ResolvedStream) -> Vec<(String, String)> {
    let Some(headers) = &stream.proxy_headers else {
        return Vec::new();
    };
    let mut entries: Vec<(&String, &String)> = headers.request.iter().collect();
    entries.sort_by(|a, b| {
        a.0.to_ascii_lowercase()
            .cmp(&b.0.to_ascii_lowercase())
            .then_with(|| a.0.cmp(b.0))
    });
    let mut seen: HashSet<String> = HashSet::new();
    let mut normalized = Vec::new();
    for (name, value) in entries {
        let value = value.trim();
        let name = name.to_ascii_lowercase();
        if value.is_empty() || !seen.insert(name.clone()) {
            continue;
        }
        normalized.push((name, value.to_owned()));
    }
    normalized
}

fn same_stream_identity(a: &ResolvedStream, b: &ResolvedStream) -> bool {
    a.url == b.url && header_identity(a) == header_identity(b)
}

/// Merge the complete re-query (`late`, from `streams()` after a
/// `streams_partial` paint) into the frozen partial resolution.
///
/// Contract the shell relies on:
/// - Frozen streams keep their exact order (call
///   [`reorder_streams`] first if the picker painted a
///   preference-ranked order); late streams append ranked among
///   themselves, exact duplicates dropped with attribution.
/// - Outcomes: the late round supersedes per addon (its
///   `Pending` becomes the real outcome; unsupported counts come
///   from the complete round, never double-counted across
///   rounds). Addons present only in the frozen round (removed
///   mid-flight) keep their frozen outcome, `Pending` included —
///   `is_partial()` then stays honestly true.
/// - Confirmed-local gate bases union, late winning per addon,
///   so a local addon that only answered late still gates.
/// - `duplicates_removed` is the late round's count plus the
///   merge drops (the complete round is authoritative; summing
///   both rounds would double-count the same duplicate).
/// - The frozen recommendation is preserved (see
///   [`MergedPartialResolution::recommended`]).
pub fn merge_partial_resolution(
    frozen: StreamResolution,
    late: StreamResolution,
    preferences: &StreamPreferences,
) -> Result<MergedPartialResolution, WiringError> {
    if frozen.requested_kind != late.requested_kind
        || frozen.requested_id != late.requested_id
        || frozen.library_key != late.library_key
    {
        return Err(WiringError::MismatchedResolution);
    }
    let frozen_recommended = recommend(&frozen.streams, preferences);
    let merged = merge_late_streams(&frozen.streams, &late.streams, preferences);

    let mut streams: Vec<ResolvedStream> = Vec::with_capacity(merged.entries.len());
    let mut added = 0usize;
    for entry in &merged.entries {
        match *entry {
            StreamOrigin::Frozen(index) => streams.push(frozen.streams[index].clone()),
            StreamOrigin::Late(index) => {
                added += 1;
                streams.push(late.streams[index].clone());
            }
        }
    }
    // Attribution for dropped exact duplicates: the late copy's
    // addon (and its own also_from) joins the kept stream's
    // also_from, mirroring the service dedup. Without this a
    // source that only answered late vanishes from the row.
    let kept_late: HashSet<usize> = merged
        .entries
        .iter()
        .filter_map(|entry| match entry {
            StreamOrigin::Late(index) => Some(*index),
            StreamOrigin::Frozen(_) => None,
        })
        .collect();
    for (index, dropped) in late.streams.iter().enumerate() {
        if kept_late.contains(&index) {
            continue;
        }
        if let Some(kept) = streams
            .iter_mut()
            .find(|kept| same_stream_identity(kept, dropped))
        {
            for addon_id in std::iter::once(&dropped.addon_id).chain(dropped.also_from.iter()) {
                if *addon_id != kept.addon_id && !kept.also_from.contains(addon_id) {
                    kept.also_from.push(addon_id.clone());
                }
            }
        }
    }

    let mut outcomes: Vec<AddonQueryOutcome> = late.outcomes.clone();
    for outcome in &frozen.outcomes {
        if !outcomes.iter().any(|o| o.addon_id == outcome.addon_id) {
            outcomes.push(outcome.clone());
        }
    }

    let mut bases = frozen.confirmed_local_bases().clone();
    for (addon_id, base) in late.confirmed_local_bases() {
        bases.insert(addon_id.clone(), base.clone());
    }

    let resolution = StreamResolution::from_parts(
        frozen.requested_kind,
        frozen.requested_id.clone(),
        frozen.library_key.clone(),
        streams,
        outcomes,
        late.duplicates_removed + merged.duplicates_dropped,
        bases,
    );
    let recommended = frozen_recommended.or_else(|| recommend(&resolution.streams, preferences));
    Ok(MergedPartialResolution {
        resolution,
        added,
        duplicates_dropped: merged.duplicates_dropped,
        recommended,
    })
}

// ---- Search with library (P1-6) --------------------------------------------

/// Search the way the shell should: library-merged when a
/// profile is known, the plain report otherwise. Works with
/// zero extensions installed — library hits still surface with
/// `SearchOutcome::NoSearchableCatalogs`, so the shell must not
/// gate search on extensions being present (the current
/// early-return is what makes saved titles unsearchable offline).
pub async fn search_with_optional_library(
    service: &MetadataService,
    profile: Option<&Profile>,
    query: &str,
    kind: Option<MediaKind>,
) -> Result<MergedSearchResults, ServiceError> {
    match profile {
        Some(profile) => service.search_with_library(profile, query, kind).await,
        None => service.search_report(query, kind).await,
    }
}

/// One search result as a tile-ready row: display item plus the
/// facts the tile/detail route needs. `details_entry` is `None`
/// for library-only hits — the tile opens local/recovery detail
/// ([`local_details`] / [`recover_details`]), never a pretend
/// addon fetch.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchResultTile {
    pub item: MediaItem,
    pub in_library: bool,
    /// Served stale by at least one source; label, don't hide.
    pub stale: bool,
    pub details_entry: Option<CatalogEntry>,
}

pub fn search_result_tiles(results: &MergedSearchResults) -> Vec<SearchResultTile> {
    results
        .entries
        .iter()
        .map(|entry| SearchResultTile {
            item: entry.item.clone(),
            in_library: entry.in_library,
            stale: entry.is_stale(),
            details_entry: entry.catalog_entry.clone(),
        })
        .collect()
}

impl MergedSearchResults {
    /// Results with no addon details route (library-only).
    pub fn library_only_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.catalog_entry.is_none())
            .count()
    }

    /// Results the user already has saved/watched, addon-backed
    /// or not.
    pub fn in_library_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.in_library).count()
    }

    /// Whether the shell should present these as usable results
    /// (possibly partial/library-only) rather than an error/empty
    /// state. `TotalFailure` with library hits is still usable —
    /// with the failure labelled, per `outcome`/`failures`.
    pub fn has_usable_results(&self) -> bool {
        !self.entries.is_empty()
            || matches!(self.outcome, SearchOutcome::Complete | SearchOutcome::Empty)
    }
}

// ---- Details recovery for library-only items (P1-6) ------------------------

/// Cap on sequential recovery attempts. Each attempt is one
/// meta fetch (cache-first); beyond this many candidate addons
/// the marginal hit rate does not justify holding the detail
/// screen, and untried candidates are reported, not hidden.
pub const MAX_DETAILS_RECOVERY_ATTEMPTS: usize = 8;

/// Why an addon is a plausible details source for an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailsCandidateBasis {
    /// The item's provider namespace is this addon's namespace
    /// (`provider_namespace(addon_id)`): it produced the item.
    ProviderNamespace,
    /// The item carries a shared IMDb id (`imdb:tt…`), which any
    /// meta addon declaring the `tt` prefix may serve. The
    /// original producer is not recorded on the library item.
    SharedImdbId,
}

/// One addon that could serve details for a library item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailsCandidate {
    pub addon_id: String,
    pub addon_name: String,
    pub kind: MediaKind,
    pub external_id: String,
    pub basis: DetailsCandidateBasis,
}

fn addon_kind_str(kind: MediaKind) -> Option<&'static str> {
    match kind {
        MediaKind::Movie => Some("movie"),
        MediaKind::Series => Some("series"),
        MediaKind::Channel => Some("channel"),
        // An episode item's external id addresses the episode,
        // not its series; there is no honest series id to ask
        // meta for. Local episodes remain readable.
        MediaKind::Episode => None,
    }
}

/// Candidate details sources for a library item, in extension
/// list order: enabled addons whose manifest declares `meta`
/// for the item's kind/id and which either produced the item
/// (namespace match) or can serve its shared IMDb id.
///
/// Namespace matching is by recomputation, never by inverting
/// the namespace: `provider_namespace` is lossy (case, dots,
/// truncation), so `org-example-cinema` must not be guessed back
/// into an addon id. Colliding namespaces yield multiple
/// candidates, tried in list order.
pub fn details_candidates(
    service: &MetadataService,
    item: &MediaItem,
) -> Result<Vec<DetailsCandidate>, ServiceError> {
    let Some(kind_str) = addon_kind_str(item.kind) else {
        return Ok(Vec::new());
    };
    let shared_imdb = item.id.provider == "imdb";
    let mut candidates = Vec::new();
    for info in service.list_extensions()? {
        if !info.enabled() {
            continue;
        }
        let Some(manifest) = &info.manifest else {
            continue;
        };
        if !manifest.supports("meta", kind_str, Some(&item.id.external_id)) {
            continue;
        }
        let basis = if provider_namespace(&manifest.id) == item.id.provider {
            DetailsCandidateBasis::ProviderNamespace
        } else if shared_imdb {
            DetailsCandidateBasis::SharedImdbId
        } else {
            continue;
        };
        candidates.push(DetailsCandidate {
            addon_id: info.id().to_owned(),
            addon_name: info.name().to_owned(),
            kind: item.kind,
            external_id: item.id.external_id.clone(),
            basis,
        });
    }
    Ok(candidates)
}

/// Details already persisted locally (item + seasons/episodes
/// from an earlier detail fetch). Paint this immediately for a
/// library-only series — its episodes and Play targets exist
/// even when no addon can be asked — then replace it if
/// [`recover_details`] succeeds, and keep it if recovery fails.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalDetails {
    pub details: MediaDetails,
    pub seasons: Vec<Season>,
}

/// Read locally persisted details for `item`. `None` when
/// nothing is stored (no item row and no episodes): the caller
/// falls back to the bare item it already holds. Seasons are
/// the stored rows, completed from episode season numbers so a
/// season with episodes always renders.
pub fn local_details(
    service: &MetadataService,
    item: &MediaItem,
) -> Result<Option<LocalDetails>, ServiceError> {
    let db = service.lock_db()?;
    let stored = db.get_media_item(&item.id)?;
    let episodes = db.list_episodes(&item.id)?;
    if stored.is_none() && episodes.is_empty() {
        return Ok(None);
    }
    let mut seasons = db.list_seasons(&item.id)?;
    let mut known: HashSet<u32> = seasons.iter().map(|season| season.number).collect();
    for episode in &episodes {
        if known.insert(episode.season_number) {
            seasons.push(Season::new(item.id.clone(), episode.season_number));
        }
    }
    seasons.sort_by_key(|season| season.number);
    Ok(Some(LocalDetails {
        details: MediaDetails {
            item: stored.unwrap_or_else(|| item.clone()),
            episodes,
        },
        seasons,
    }))
}

/// One failed recovery attempt, attributed. `error` is the
/// service error's redacted display form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailsAttempt {
    pub addon_id: String,
    pub addon_name: String,
    pub error: String,
}

/// Outcome of [`recover_details`]. Every branch is presentable:
/// recovered details, an honest "no source can be asked", or
/// attributed failures — never a bare error screen when local
/// details exist.
#[derive(Debug, Clone, PartialEq)]
pub enum DetailsRecoveryOutcome {
    Recovered {
        report: Box<DetailReport>,
        candidate: DetailsCandidate,
        /// Attempts that failed before the successful one.
        prior_attempts: Vec<DetailsAttempt>,
    },
    /// No enabled addon can serve this item (uninstalled,
    /// disabled, namespace orphan, or episode item).
    NoCandidate,
    AllFailed {
        attempts: Vec<DetailsAttempt>,
        /// Candidates beyond the attempt cap, not tried.
        untried_candidates: usize,
    },
}

/// Recover full details (episodes included) for a library item
/// via `details_by_id` semantics, trying [`details_candidates`]
/// sequentially (cache-first per addon), capped at
/// [`MAX_DETAILS_RECOVERY_ATTEMPTS`], stopping at first success.
///
/// Privacy shape: the item's external id is sent only to enabled
/// addons declaring `meta` for it, one at a time, on the user's
/// explicit detail open — the same disclosure a catalog-tile
/// detail fetch makes, widened only for shared IMDb ids whose
/// producer was not recorded.
pub async fn recover_details(
    service: &MetadataService,
    item: &MediaItem,
) -> Result<DetailsRecoveryOutcome, ServiceError> {
    let candidates = details_candidates(service, item)?;
    if candidates.is_empty() {
        return Ok(DetailsRecoveryOutcome::NoCandidate);
    }
    let untried = candidates
        .len()
        .saturating_sub(MAX_DETAILS_RECOVERY_ATTEMPTS);
    let mut attempts = Vec::new();
    for candidate in candidates.into_iter().take(MAX_DETAILS_RECOVERY_ATTEMPTS) {
        // Candidates only exist for kinds with an addon kind
        // string (`details_candidates` filters episodes out).
        let Some(kind_str) = addon_kind_str(candidate.kind) else {
            continue;
        };
        // `details_report` over a synthetic entry: the service
        // only reads addon/kind/external id from it, and the
        // report carries the freshness `details_by_id` drops.
        let entry = CatalogEntry {
            addon_id: candidate.addon_id.clone(),
            addon_name: candidate.addon_name.clone(),
            catalog_kind: kind_str.to_owned(),
            catalog_id: String::new(),
            addon_kind: kind_str.to_owned(),
            external_id: candidate.external_id.clone(),
            item: item.clone(),
        };
        match service.details_report(&entry).await {
            Ok(report) => {
                return Ok(DetailsRecoveryOutcome::Recovered {
                    report: Box::new(report),
                    candidate,
                    prior_attempts: attempts,
                });
            }
            Err(error) => attempts.push(DetailsAttempt {
                addon_id: candidate.addon_id,
                addon_name: candidate.addon_name,
                error: error.to_string(),
            }),
        }
    }
    Ok(DetailsRecoveryOutcome::AllFailed {
        attempts,
        untried_candidates: untried,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams::{AddonOutcomeStatus, ResourceKind, Seekability};
    use crate::test_support::{FixtureResponse, FixtureServer};
    use lighthouse_core::{Episode, MediaId};
    use lighthouse_db::Database;
    use std::collections::HashMap as StdHashMap;
    use url::Url;

    fn service() -> MetadataService {
        MetadataService::new(Database::open_in_memory().unwrap()).unwrap()
    }

    fn entry(addon: &str, kind: &str, catalog: &str, external: &str) -> CatalogEntry {
        CatalogEntry {
            addon_id: addon.to_owned(),
            addon_name: format!("{addon} name"),
            catalog_kind: kind.to_owned(),
            catalog_id: catalog.to_owned(),
            addon_kind: kind.to_owned(),
            external_id: external.to_owned(),
            item: MediaItem::new(
                MediaId::imdb(external).unwrap(),
                MediaKind::Movie,
                format!("Film {external}"),
            ),
        }
    }

    fn row(
        addon: &str,
        kind: &str,
        catalog: &str,
        skip: u32,
        next_skip: Option<u32>,
        externals: &[&str],
    ) -> CatalogRow {
        CatalogRow {
            addon_id: addon.to_owned(),
            addon_name: format!("{addon} name"),
            catalog_kind: kind.to_owned(),
            catalog_id: catalog.to_owned(),
            catalog_name: catalog.to_owned(),
            entries: externals
                .iter()
                .map(|external| entry(addon, kind, catalog, external))
                .collect(),
            error: None,
            from_cache: false,
            skip,
            next_skip,
            extra: Vec::new(),
        }
    }

    fn report(rows: Vec<CatalogRow>, freshness: Vec<CacheFreshness>) -> CatalogPageReport {
        CatalogPageReport {
            page: CatalogPage { rows },
            freshness,
        }
    }

    #[test]
    fn pager_guards_double_begin_and_merges_only_ticket_row() {
        let key_a = CatalogKey {
            addon_id: "a".into(),
            catalog_kind: "movie".into(),
            catalog_id: "top".into(),
        };
        let key_b = CatalogKey {
            addon_id: "b".into(),
            catalog_kind: "movie".into(),
            catalog_id: "top".into(),
        };
        let mut pager = CatalogPager::new(
            CatalogQuery::browse(),
            report(
                vec![
                    row("a", "movie", "top", 0, Some(2), &["tt0000001", "tt0000002"]),
                    row("b", "movie", "top", 0, Some(2), &["tt0000011", "tt0000012"]),
                ],
                vec![CacheFreshness::Live, CacheFreshness::Live],
            ),
        );
        assert_eq!(
            pager.load_more_candidates(),
            vec![key_a.clone(), key_b.clone()]
        );

        let ticket = pager.begin_load_more(&key_a).expect("candidate");
        assert_eq!(ticket.offset, 2);
        assert_eq!(ticket.query.skip, 2);
        assert_eq!(
            ticket.query.only,
            Some(key_a.clone()),
            "ticket fetch is targeted at its own catalog (§1b)"
        );
        assert!(
            pager.begin_load_more(&key_a).is_none(),
            "double-click guard"
        );
        assert!(pager.is_loading(&key_a));

        // Global-skip fetch returns both rails at skip=2. Only the
        // ticket row may merge; B must not advance/terminate.
        let fetched = report(
            vec![
                row("a", "movie", "top", 2, Some(4), &["tt0000002", "tt0000003"]),
                row("b", "movie", "top", 2, None, &[]),
            ],
            vec![
                CacheFreshness::StaleCache { fresh_until: 42 },
                CacheFreshness::Live,
            ],
        );
        let merged = pager.finish_load_more(&ticket, fetched).expect("current");
        assert_eq!(merged.outcome, LoadMoreOutcome::Complete);
        assert_eq!(merged.added, 1);
        assert_eq!(merged.duplicates, 1);
        let a = pager.row(&key_a).unwrap();
        assert_eq!(a.entries.len(), 3);
        assert_eq!(a.next_skip, Some(4));
        let b = pager.row(&key_b).unwrap();
        assert_eq!(b.entries.len(), 2, "other rail untouched");
        assert_eq!(b.next_skip, Some(2), "other rail not terminated");
        assert_eq!(
            pager.freshness()[0],
            CacheFreshness::StaleCache { fresh_until: 42 },
            "merged row freshness follows the fetched page"
        );
        assert_eq!(pager.freshness()[1], CacheFreshness::Live);
        assert!(!pager.any_loading());
        // Re-finishing the same ticket is a no-op.
        assert!(pager
            .finish_load_more(&ticket, report(vec![], vec![]))
            .is_none());
    }

    #[test]
    fn pager_stale_ticket_after_reset_and_cancel_retry() {
        let key = CatalogKey {
            addon_id: "a".into(),
            catalog_kind: "movie".into(),
            catalog_id: "top".into(),
        };
        let first = || {
            report(
                vec![row("a", "movie", "top", 0, Some(1), &["tt0000001"])],
                vec![CacheFreshness::Live],
            )
        };
        let mut pager = CatalogPager::new(CatalogQuery::browse(), first());
        let ticket = pager.begin_load_more(&key).unwrap();
        pager.reset(CatalogQuery::browse(), first());
        assert!(
            pager
                .finish_load_more(
                    &ticket,
                    report(
                        vec![row("a", "movie", "top", 1, None, &["tt0000002"])],
                        vec![CacheFreshness::Live],
                    ),
                )
                .is_none(),
            "pre-refresh page must not land"
        );
        assert_eq!(pager.row(&key).unwrap().entries.len(), 1);

        let ticket = pager.begin_load_more(&key).unwrap();
        assert!(pager.cancel_load_more(&ticket));
        assert!(pager.begin_load_more(&key).is_some(), "retry after cancel");
    }

    #[test]
    fn pager_ticket_from_dropped_instance_is_stale_against_new_pager() {
        let key = CatalogKey {
            addon_id: "a".into(),
            catalog_kind: "movie".into(),
            catalog_id: "top".into(),
        };
        let first = || {
            report(
                vec![row("a", "movie", "top", 0, Some(1), &["tt0000001"])],
                vec![CacheFreshness::Live],
            )
        };
        let mut dropped = CatalogPager::new(CatalogQuery::browse(), first());
        let old_ticket = dropped.begin_load_more(&key).unwrap();
        drop(dropped);
        // Shell cleared the pager (empty/disabled) and installed a
        // fresh one; the old ticket must not finish/cancel the new
        // pager's same-key in-flight load.
        let mut pager = CatalogPager::new(CatalogQuery::browse(), first());
        let ticket = pager.begin_load_more(&key).unwrap();
        assert!(!pager.cancel_load_more(&old_ticket));
        assert!(pager
            .finish_load_more(
                &old_ticket,
                report(
                    vec![row("a", "movie", "top", 1, None, &["tt0000002"])],
                    vec![CacheFreshness::Live],
                ),
            )
            .is_none());
        assert!(pager.is_loading(&key), "new ticket still in flight");
        assert!(pager
            .finish_load_more(
                &ticket,
                report(
                    vec![row("a", "movie", "top", 1, None, &["tt0000002"])],
                    vec![CacheFreshness::Live],
                ),
            )
            .is_some());
        assert_eq!(pager.row(&key).unwrap().entries.len(), 2);
    }

    #[test]
    fn pager_missing_fetched_row_is_attributed_failure_not_termination() {
        let key = CatalogKey {
            addon_id: "a".into(),
            catalog_kind: "movie".into(),
            catalog_id: "top".into(),
        };
        let mut pager = CatalogPager::new(
            CatalogQuery::browse(),
            report(
                vec![row("a", "movie", "top", 0, Some(1), &["tt0000001"])],
                vec![CacheFreshness::Live],
            ),
        );
        let ticket = pager.begin_load_more(&key).unwrap();
        let merged = pager
            .finish_load_more(&ticket, report(vec![], vec![]))
            .unwrap();
        assert_eq!(merged.outcome, LoadMoreOutcome::TotalFailure);
        assert_eq!(merged.catalogs[0].status, LoadMoreStatus::Failed);
        assert!(!merged.retryable(), "vanished catalog is not retryable");
        let row = pager.row(&key).unwrap();
        assert_eq!(row.entries.len(), 1);
        assert_eq!(row.next_skip, Some(1), "offset preserved");
    }

    fn stream(addon: &str, name: &str, url: &str, resolution: u16) -> ResolvedStream {
        ResolvedStream {
            addon_id: addon.to_owned(),
            addon_name: format!("{addon} name"),
            also_from: Vec::new(),
            name: Some(name.to_owned()),
            title: Some(name.to_owned()),
            description: None,
            url: Url::parse(url).unwrap(),
            resolution: Some(resolution),
            badges: Vec::new(),
            seekability: Seekability::Unknown,
            binge_group: None,
            filename: Some(format!("{name}.mkv")),
            video_hash: None,
            video_size: Some(1_000_000_000),
            not_web_ready: false,
            proxy_headers: None,
            embedded_subtitles: Vec::new(),
            rejected_embedded_subtitles: 0,
        }
    }

    fn outcome(addon: &str, status: AddonOutcomeStatus) -> AddonQueryOutcome {
        AddonQueryOutcome {
            addon_id: addon.to_owned(),
            addon_name: format!("{addon} name"),
            resource: ResourceKind::Stream,
            queried: true,
            from_cache: false,
            status,
            returned: 0,
            accepted: 0,
            unsupported: Vec::new(),
            message: None,
        }
    }

    fn resolution(
        streams: Vec<ResolvedStream>,
        outcomes: Vec<AddonQueryOutcome>,
    ) -> StreamResolution {
        StreamResolution::from_parts(
            MediaKind::Movie,
            "tt0000001".into(),
            None,
            streams,
            outcomes,
            0,
            StdHashMap::new(),
        )
    }

    #[test]
    fn group_resolution_resolves_names_and_retains_alternates() {
        let mut dup = stream(
            "b",
            "Film 2024 1080p",
            "https://cdn.example.org/b.mkv",
            1080,
        );
        dup.also_from = vec!["c".into()];
        let res = resolution(
            vec![
                stream(
                    "a",
                    "Film 2024 1080p",
                    "https://cdn.example.org/a.mkv",
                    1080,
                ),
                dup,
                stream("a", "Other 720p", "https://cdn.example.org/other.mkv", 720),
            ],
            vec![
                outcome("a", AddonOutcomeStatus::Ok),
                outcome("b", AddonOutcomeStatus::Ok),
                outcome("c", AddonOutcomeStatus::Ok),
            ],
        );
        let groups = group_resolution(&res, &StreamPreferences::new());
        assert_eq!(groups.len(), 2, "{groups:?}");
        let grouped = groups
            .iter()
            .find(|group| group.member_count() == 2)
            .expect("file-equivalent pair grouped");
        assert_eq!(grouped.tier, DedupTier::FileEquivalent);
        // Representative first (whichever copy ranks best — the
        // corroborated copy may win), then the rest by name.
        assert_eq!(
            grouped.addon_names[0],
            res.streams[grouped.representative].addon_name
        );
        assert!(grouped.addon_names.contains(&"a name".to_owned()));
        assert!(grouped.addon_names.contains(&"b name".to_owned()));
        assert!(grouped.addon_names.contains(&"c name".to_owned()));
        assert!(
            grouped
                .addon_names
                .iter()
                .all(|name| name.ends_with(" name")),
            "names, not ids: {:?}",
            grouped.addon_names
        );
    }

    #[test]
    fn merge_partial_preserves_prefix_pick_outcomes_and_bases() {
        let frozen_stream = stream("a", "Film 720p", "https://cdn.example.org/a.mkv", 720);
        let frozen = resolution(
            vec![frozen_stream],
            vec![
                outcome("a", AddonOutcomeStatus::Ok),
                outcome("b", AddonOutcomeStatus::Pending),
            ],
        );
        assert!(frozen.is_partial());

        // Late round: a better stream, an exact duplicate of the
        // frozen one from b, and b's real outcome.
        let late = StreamResolution::from_parts(
            MediaKind::Movie,
            "tt0000001".into(),
            None,
            vec![
                stream("b", "Film 2160p", "https://cdn.example.org/b.mkv", 2160),
                stream("b", "Film 720p", "https://cdn.example.org/a.mkv", 720),
            ],
            vec![
                outcome("a", AddonOutcomeStatus::Ok),
                outcome("b", AddonOutcomeStatus::Ok),
            ],
            1,
            StdHashMap::from([(
                "b".to_owned(),
                Url::parse("http://127.0.0.1:7000/").unwrap(),
            )]),
        );
        let merged = merge_partial_resolution(frozen, late, &StreamPreferences::new()).unwrap();
        assert_eq!(merged.added, 1);
        assert_eq!(merged.duplicates_dropped, 1);
        let urls: Vec<&str> = merged
            .resolution
            .streams
            .iter()
            .map(|stream| stream.url.as_str())
            .collect();
        assert_eq!(
            urls,
            [
                "https://cdn.example.org/a.mkv",
                "https://cdn.example.org/b.mkv"
            ],
            "frozen prefix first, late appended"
        );
        assert_eq!(
            merged.resolution.streams[0].also_from,
            vec!["b".to_owned()],
            "dropped duplicate attribution retained"
        );
        assert!(!merged.resolution.is_partial(), "pending superseded");
        assert_eq!(merged.resolution.duplicates_removed, 2);
        assert!(
            merged.resolution.confirmed_local_base_for("b").is_some(),
            "late local base retained for the gate"
        );
        let pick = merged.recommended.expect("frozen pick preserved");
        assert_eq!(pick.index, 0, "late 2160p does not steal the earned pick");
    }

    #[test]
    fn merge_partial_rejects_mismatched_request_and_reorder_validates() {
        let frozen = resolution(vec![], vec![]);
        let mut late = resolution(vec![], vec![]);
        late.requested_id = "tt0000002".into();
        assert_eq!(
            merge_partial_resolution(frozen, late, &StreamPreferences::new()),
            Err(WiringError::MismatchedResolution)
        );

        let mut res = resolution(
            vec![
                stream("a", "One", "https://cdn.example.org/1.mkv", 720),
                stream("a", "Two", "https://cdn.example.org/2.mkv", 1080),
            ],
            vec![],
        );
        assert!(!reorder_streams(&mut res, &[0, 0]));
        assert_eq!(res.streams[0].name.as_deref(), Some("One"));
        assert!(reorder_streams(&mut res, &[1, 0]));
        assert_eq!(res.streams[0].name.as_deref(), Some("Two"));
    }

    #[tokio::test]
    async fn search_library_only_with_no_extensions() {
        let svc = service();
        let profile = Profile::new("Alex");
        {
            let db = svc.lock_db().unwrap();
            db.create_profile(&profile, 1).unwrap();
            let item = MediaItem::new(
                MediaId::imdb("tt0000999").unwrap(),
                MediaKind::Movie,
                "Fixture Library Only",
            );
            db.upsert_media_item(&item, 1).unwrap();
            db.add_favorite(profile.id, &item.id, 1).unwrap();
        }
        let results = search_with_optional_library(&svc, Some(&profile), "fixture", None)
            .await
            .unwrap();
        assert_eq!(results.outcome, SearchOutcome::NoSearchableCatalogs);
        assert_eq!(results.entries.len(), 1);
        assert_eq!(results.library_only_count(), 1);
        assert!(results.has_usable_results());
        let tiles = search_result_tiles(&results);
        assert!(tiles[0].in_library);
        assert!(tiles[0].details_entry.is_none());

        let plain = search_with_optional_library(&svc, None, "fixture", None)
            .await
            .unwrap();
        assert!(plain.entries.is_empty());
    }

    #[tokio::test]
    async fn details_recovery_and_local_episodes() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/meta/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.meta","version":"1.0.0","name":"Meta Fixture",
                    "resources":["meta"],"types":["series"],"idPrefixes":["tt","custom:"],
                    "catalogs":[]}"#,
            ),
        );
        server.set_route(
            "/meta/meta/series/tt0000010.json",
            FixtureResponse::json(
                r#"{"meta":{"id":"tt0000010","type":"series","name":"Recovered Show",
                    "videos":[{"id":"tt0000010:1:1","title":"Pilot","season":1,"episode":1}]}}"#,
            ),
        );
        let svc = service();
        svc.install_extension(&server.url("/meta")).await.unwrap();

        // Library-only series (shared IMDb id): candidates + recovery.
        let show = MediaItem::new(
            MediaId::imdb("tt0000010").unwrap(),
            MediaKind::Series,
            "Recovered Show",
        );
        let candidates = details_candidates(&svc, &show).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].basis, DetailsCandidateBasis::SharedImdbId);
        match recover_details(&svc, &show).await.unwrap() {
            DetailsRecoveryOutcome::Recovered { report, .. } => {
                assert_eq!(report.result.details.episodes.len(), 1);
                assert_eq!(report.result.details.item.id, show.id);
            }
            other => panic!("expected recovery, got {other:?}"),
        }
        // Recovery persisted episodes: local read now serves them
        // with no addon round-trip.
        let local = local_details(&svc, &show).unwrap().expect("persisted");
        assert_eq!(local.details.episodes.len(), 1);
        assert_eq!(local.seasons.len(), 1);

        // Namespace-orphan item: no candidate, but seeded local
        // episodes still read back.
        let orphan = MediaItem::new(
            MediaId::new("org-example-gone", "custom:1").unwrap(),
            MediaKind::Series,
            "Orphan Show",
        );
        assert!(details_candidates(&svc, &orphan).unwrap().is_empty());
        assert_eq!(
            recover_details(&svc, &orphan).await.unwrap(),
            DetailsRecoveryOutcome::NoCandidate
        );
        {
            let db = svc.lock_db().unwrap();
            db.upsert_media_item(&orphan, 1).unwrap();
            db.upsert_episode(&Episode::new(orphan.id.clone(), 2, 3, "Kept Episode"))
                .unwrap();
        }
        let local = local_details(&svc, &orphan).unwrap().expect("seeded");
        assert_eq!(local.details.episodes[0].title, "Kept Episode");
        assert_eq!(local.seasons[0].number, 2, "season derived from episodes");

        // Nothing stored, nothing to ask: honest None.
        let unknown = MediaItem::new(
            MediaId::imdb("tt0000777").unwrap(),
            MediaKind::Movie,
            "Unknown",
        );
        assert!(local_details(&svc, &unknown).unwrap().is_none());
    }
}
