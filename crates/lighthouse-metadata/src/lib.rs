//! Metadata backend for Lighthouse.
//!
//! The backend is [`MetadataService`] (extension install / catalog /
//! search / details / stream+subtitle resolution over `lighthouse-db` +
//! `lighthouse-addon`, cache-first, bounded fan-out) and [`ImageCache`]
//! (bounded, TTL'd on-disk artwork cache) and [`SubtitleFetcher`]
//! (bounded, egress-gated fetch-to-file for external subtitles). The pure addon→`lighthouse-core` mapping functions the service
//! uses (`preview_into_item`, `detail_into_details`, …) live in the
//! private `addon` module and are re-exported here. The curated
//! default addon registry lives in [`registry`]: verified manifest
//! URLs for remote services, seeded on first launch per terms.

mod addon;
pub mod details;
pub mod discovery;
mod health;
mod image_cache;
pub mod known;
mod next_up;
pub mod official;
mod orchestrator;
mod people;
pub mod registry;
mod selection;
mod service;
mod streams;
mod subtitle_fetch;
#[cfg(test)]
mod test_support;
mod title_facts;
mod wiring;

use lighthouse_core::{Episode, MediaItem};
use thiserror::Error;

pub use addon::{
    detail_extras, detail_into_detailed_details, detail_into_details, detail_to_detailed_details,
    detail_to_details, media_id_for, media_kind_from_addon, merge_richer_detailed_details,
    merge_richer_details, merge_richer_extras, merge_richer_item, parse_release_year,
    playback_hints, preview_into_item, preview_to_item, provider_namespace, video_to_episode,
    DetailExtras, DetailedMediaDetails, DetailsPlaybackHints, VideoPlaybackHint,
};
pub use details::{
    Availability, DetailedDetailReport, DetailedDetailResult, PlayTarget, StreamPlan,
};
pub use discovery::{
    merge_search_results, merge_search_rows, normalize_genres, rank_search_entries, title_match,
    CacheFreshness, CatalogLoadMore, CatalogPagination, GenreCoverage, LoadMoreOutcome,
    LoadMoreRejection, LoadMoreRejectionReason, LoadMoreReport, LoadMoreStatus, MergedSearchEntry,
    MergedSearchResults, MetadataProvenance, MetadataSource, SearchFailure, SearchOutcome,
    TitleMatch, MAX_GENRES_PER_ITEM, MAX_GENRE_LABEL_CHARS,
};
pub use health::{DEGRADED_FAILURE_THRESHOLD, DEGRADED_RECOVERY_PROBE_AFTER_SECS};
pub use image_cache::{
    image_dimensions, DecodeAdmission, DecodeGate, DecodePermit, DecodeSizeHint, ImageCache,
    ImageCacheConfig, ImageCacheError, ImageCacheStats, PruneReport,
};
pub use lighthouse_db::{ExtensionErrorKind, ExtensionHealth};
pub use next_up::{next_up_episode, NextUp, NextUpReason};
pub use orchestrator::{
    DriverState, FallbackOrchestrator, OrchestratorOutcome, PlaybackDriver, PlaybackSession,
};
pub use people::Person;
pub use selection::{
    canonical_language, group_streams, merge_late_streams, plan_fallback, rank_streams,
    rank_subtitles, recommend, stream_attributes, Attributed, DedupTier, ExcludedReason,
    FallbackAttempt, FallbackPlan, HdrKind, HdrPreference, MergedStreams, PlaybackPreservation,
    Provenance, RecommendedPick, ScoredStream, ScoredSubtitle, SelectionOrigin, SelectionReason,
    StreamAttributes, StreamGroup, StreamOrigin, StreamPreferences, SubtitleKind,
    SubtitlePreferences, FALLBACK_BUDGET, MAX_FALLBACK_ATTEMPTS,
};
pub use service::{
    CatalogEntry, CatalogError, CatalogPage, CatalogPageReport, CatalogQuery, CatalogRow,
    DetailReport, DetailResult, ExtensionInfo, ExtensionUpdatePreview, MetadataService,
    MetadataServiceConfig, PartialCatalogPageReport, SearchResults, ServiceError, MAX_CATALOG_JOBS,
    MAX_CATALOG_TIMEOUT, MAX_LIBRARY_SEARCH_CANDIDATES, MAX_SERVICE_CONCURRENCY, MAX_SERVICE_TTL,
    MAX_STREAM_TIMEOUT, STALE_SERVE_WINDOW_SECS,
};
pub use streams::{
    AddonOutcomeStatus, AddonQueryOutcome, NotQueriedReason, ResolvedStream, ResolvedSubtitle,
    ResourceKind, Seekability, StreamBadge, StreamRequest, StreamResolution, SubtitleRequest,
    SubtitleResolution, TorrentSource, UnsupportedCount, UnsupportedStreamReason,
    DEFAULT_STREAM_TIMEOUT,
};
pub use subtitle_fetch::{
    FetchedSubtitle, SubtitleCacheStats, SubtitleFetchConfig, SubtitleFetchError, SubtitleFetcher,
    SubtitleFormat, SubtitlePruneReport, MAX_SUBTITLE_FETCH_BYTES, MAX_SUBTITLE_FETCH_TIMEOUT,
};
pub use title_facts::{is_imdb_id, CatalogFacts, TitleTraits, EPISODE_GUIDE_ID};
pub use wiring::{
    details_candidates, group_resolution, local_details, merge_partial_resolution, recover_details,
    reorder_streams, search_result_tiles, search_with_optional_library, CatalogKey, CatalogPager,
    DetailsAttempt, DetailsCandidate, DetailsCandidateBasis, DetailsRecoveryOutcome,
    GroupedStreamRow, LoadMoreTicket, LocalDetails, MergedPartialResolution, SearchResultTile,
    WiringError, MAX_DETAILS_RECOVERY_ATTEMPTS,
};

/// Full details for one item: the item itself plus its episodes
/// (empty for movies and channels).
#[derive(Debug, Clone, PartialEq)]
pub struct MediaDetails {
    pub item: MediaItem,
    pub episodes: Vec<Episode>,
}

/// Why an addon payload could not be mapped into `lighthouse-core` types.
/// The service stringifies this into its own error / skip log; transport
/// failures never reach the mapping layer.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProviderError {
    #[error("invalid provider response: {0}")]
    InvalidResponse(String),
}
