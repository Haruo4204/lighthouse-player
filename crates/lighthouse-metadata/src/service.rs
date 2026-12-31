//! The M3 backend service: extension install/list/enable/disable/
//! uninstall, catalog browsing, cross-addon search, and meta details —
//! all persisted/cached in `lighthouse-db`, all network access through the
//! hardened `lighthouse-addon` transport.
//!
//! Design notes:
//! - Extensions are data, never code. Installing fetches and validates a
//!   manifest; the raw manifest JSON is stored on the install record so
//!   catalog definitions work offline and across restarts.
//! - Cache-first: catalog/meta responses are stored raw in
//!   `cached_metadata` with a TTL (honoring an addon's `cacheMaxAge`
//!   when it is shorter than ours). Fresh cache is served with no
//!   network request; expired entries are refetched.
//! - Fan-out is bounded by a semaphore; a failing addon degrades to an
//!   error row/entry, never a failed screen. Row/entry order is
//!   deterministic (install order, then manifest catalog order, then
//!   response order) regardless of completion order.
//! - Addon health is recorded per fan-out (one outcome per addon,
//!   closed error kinds only — never error text) and degraded
//!   addons are deprioritized/skipped between single-job recovery
//!   probes; see `crate::health` for the policy and its exclusions.
//! - Fan-out fetches get exactly one bounded retry on transient
//!   faults (gateway 502/503/504, connect/body/request transport
//!   errors) after a short jittered backoff, only while the
//!   fan-out deadline still has room; 429/500/timeout/malformed/
//!   oversized are never retried (rate-limit and app errors are
//!   answered by the degraded gate + manual Retry, not a storm).
//!   `catalogs_partial` is the paint-early variant: rows
//!   still in flight at a soft deadline come back named pending
//!   (stale copy painted when one exists) instead of holding Home
//!   behind the slowest addon, mirroring `streams_partial`.
//! - Privacy: only `catalog`, `meta`, and — when the user opens a
//!   title's sources/subtitles — `stream`/`subtitles` resources are
//!   ever requested (see `streams`). Addon `player`/`library` event
//!   resources are never sent.
//! - Identity is `(manifest id, origin)`: a manifest id is
//!   self-asserted, so the same id arriving from a different origin
//!   never inherits the installed addon's enabled state, settings, or
//!   transport URL — install refuses with
//!   [`ServiceError::IdentityConflict`] unless the caller explicitly
//!   uses `install_extension_replacing`. Refreshing re-checks consent:
//!   a manifest that gains resources/catalogs/config, changes its
//!   name, or escalates its `behaviorHints` (EXT-4) is refused with
//!   [`ServiceError::ReconsentRequired`] and the stored manifest is
//!   left unchanged; resubmitting refresh/reinstall never confirms
//!   it (EXT-5) — reconsent goes through
//!   `preview_extension_update`/`confirm_extension_update` over the
//!   stored URL, which is never exposed (EXT-6). The same gate applies to a
//!   same-origin reinstall (EXT-3): escalation is accepted only when
//!   the install is bound to a preview of that exact manifest
//!   (`install_extension_bound`, EXT-1 — expected id + consent
//!   fingerprint from [`MetadataService::manifest_consent_fingerprint`]),
//!   and newly-on `adult`/`p2p`/`configurationRequired` hints still
//!   force the extension disabled until explicit opt-in.
//! - `behaviorHints` are enforced at install: `adult` / `p2p` /
//!   `configurationRequired` addons start disabled, with the reason
//!   surfaced on [`ExtensionInfo`], until the user enables them.
//! - Config tokens embedded in addon URLs never reach error strings
//!   or logs: `lighthouse-addon` redacts at error construction, and every
//!   error crossing this module's boundary is passed through
//!   [`redact_text`] again.
//! - Search text is never stored in cache keys (SHA-256 of the query
//!   instead), uninstall purges the addon's cache/settings rows, and
//!   construction runs the startup cache purge (expired + 64 MiB).
//! - No providers are bundled or hardcoded; with nothing installed,
//!   every query returns empty.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lighthouse_addon::{
    build_client_for_base, catalog_url, fetch_json_with_class, manifest_url, meta_url,
    trust_class_for_base, validate_addon_supplied_url, validate_base_url_with_class, AddonClient,
    AddonError, CatalogDef, CatalogExtraDef, CatalogResponse, Manifest, MetaResponse, TrustClass,
};
use lighthouse_core::{MediaId, MediaIdentity, MediaItem, MediaKind, Profile, Season};
use lighthouse_db::{
    Database, DbError, ExtensionErrorKind, ExtensionHealth, InstalledExtension,
    CACHED_METADATA_MAX_BYTES,
};
use serde::Deserialize;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

use crate::addon::{
    detail_into_detailed_details, media_id_for, media_kind_from_addon,
    merge_richer_detailed_details, preview_into_item, provider_namespace, DetailExtras,
    DetailedMediaDetails, DetailsPlaybackHints,
};
use crate::discovery::{merge_search_rows, CacheFreshness, MergedSearchResults};
use crate::health::{
    error_kind, record as record_health, service_error_kind, GateDecision, HealthGate,
    HealthOutcome, OutcomeCollector, DEGRADED_SKIP_MESSAGE,
};
use crate::image_cache::sha256_hex;
use crate::wiring::CatalogKey;
use crate::MediaDetails;

/// Hard cap on fan-out concurrency after sanitization. More parallel
/// addon requests than this only exhausts sockets/file descriptors;
/// the semaphore queue absorbs the rest.
pub const MAX_SERVICE_CONCURRENCY: usize = 64;
/// Hard cap on any cache TTL after sanitization (30 days). Longer
/// freshness than this is never intentional for addon data, and the
/// cap keeps `now + ttl` expiry arithmetic far from overflow.
pub const MAX_SERVICE_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Hard cap on the per-addon stream/subtitle deadline.
pub const MAX_STREAM_TIMEOUT: Duration = Duration::from_secs(120);
/// Hard cap on the total catalog fan-out deadline.
pub const MAX_CATALOG_TIMEOUT: Duration = Duration::from_secs(120);
/// Hard cap on planned catalog jobs per `catalogs()` call after
/// sanitization, however many addons/catalogs are installed.
pub const MAX_CATALOG_JOBS: usize = 1024;
/// How long past its freshness TTL a catalog/meta cache entry may
/// still be served when the refetch fails or times out
/// (stale-serving: offline must not mean an empty Home). Stale data
/// is only ever served on fetch failure, never in preference to a
/// successful refetch, and is labelled via
/// [`CacheFreshness::StaleCache`] in the `*_report` APIs. Stream/
/// subtitle responses are excluded: their URLs expire.
pub const STALE_SERVE_WINDOW_SECS: i64 = 7 * 24 * 60 * 60;
/// Cap on library items considered by `search_with_library`
/// (favorites, then collections, then progress), so a huge library
/// cannot make search unbounded.
pub const MAX_LIBRARY_SEARCH_CANDIDATES: usize = 1_000;

/// Service tuning. Every field is sanitized at construction
/// ([`MetadataServiceConfig::sanitized`]): absurd values (concurrency
/// past tokio's permit cap, TTLs that overflow expiry arithmetic)
/// are clamped instead of panicking, so a corrupt settings file can
/// never crash startup. [`MetadataService::config`] returns the
/// sanitized values actually in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataServiceConfig {
    /// How long a catalog response stays fresh (default 30 min).
    pub catalog_ttl: Duration,
    /// How long a meta response stays fresh (default 6 h).
    pub meta_ttl: Duration,
    /// Maximum concurrent addon requests during fan-out (default 8).
    pub max_concurrency: usize,
    /// How long a stream response stays fresh (default 5 min; stream
    /// URLs are often signed/expiring, so this stays short).
    pub stream_ttl: Duration,
    /// How long a subtitles response stays fresh (default 15 min).
    pub subtitle_ttl: Duration,
    /// Per-addon deadline for stream/subtitle fan-out (default 5 s),
    /// covering semaphore queueing plus the fetch itself, so total
    /// `streams()` latency is bounded by roughly this deadline no
    /// matter how many addons are installed. A slower (or starved)
    /// addon degrades to a `Timeout` outcome; it never holds the
    /// whole screen hostage (SPI-02).
    pub stream_timeout: Duration,
    /// Total deadline for one `catalogs()` fan-out (default 15 s,
    /// the transport's per-request timeout), covering semaphore
    /// queueing plus the fetch itself — mirroring `stream_timeout`
    /// semantics (F-AGG1). Catalogs still queued or in flight at
    /// the deadline degrade to per-row errors; completed and
    /// cache-served rows are preserved. Without this, worst-case
    /// latency was `ceil(jobs / max_concurrency) × 15 s`.
    pub catalog_timeout: Duration,
    /// Maximum catalog jobs planned per `catalogs()` call (default
    /// 256), in deterministic plan order (install order, then
    /// manifest catalog order). Per-extension error rows (no stored
    /// manifest, unusable transport, client construction failure)
    /// count against the same cap (CS-4). Catalogs/extensions
    /// beyond the cap are not queried and are reported as one
    /// summary error row, so retained rows stay bounded (cap + 1)
    /// however many addons are installed (F-AGG1).
    pub max_catalog_jobs: usize,
    /// How long a catalog that failed is left alone before it is
    /// asked again (default zero: ask every time). A catalog that
    /// takes many seconds to say no would otherwise delay every
    /// page it belongs to, on every visit. Kept in memory only;
    /// [`MetadataService::retry_failed_catalogs`] clears it.
    pub failure_backoff: Duration,
}

impl MetadataServiceConfig {
    /// Clamp every field into the range the service can honor:
    /// concurrency `1..=64`, TTLs at most 30 days (zero stays zero:
    /// caching off), stream/catalog timeouts at most 120 s, planned
    /// catalog jobs `1..=1024`. Applied by every
    /// constructor; also callable by settings code to preview what
    /// will actually take effect.
    pub fn sanitized(self) -> Self {
        Self {
            catalog_ttl: self.catalog_ttl.min(MAX_SERVICE_TTL),
            meta_ttl: self.meta_ttl.min(MAX_SERVICE_TTL),
            max_concurrency: self.max_concurrency.clamp(1, MAX_SERVICE_CONCURRENCY),
            stream_ttl: self.stream_ttl.min(MAX_SERVICE_TTL),
            subtitle_ttl: self.subtitle_ttl.min(MAX_SERVICE_TTL),
            stream_timeout: self.stream_timeout.min(MAX_STREAM_TIMEOUT),
            catalog_timeout: self.catalog_timeout.min(MAX_CATALOG_TIMEOUT),
            max_catalog_jobs: self.max_catalog_jobs.clamp(1, MAX_CATALOG_JOBS),
            failure_backoff: self.failure_backoff.min(MAX_SERVICE_TTL),
        }
    }
}

impl Default for MetadataServiceConfig {
    fn default() -> Self {
        Self {
            catalog_ttl: Duration::from_secs(30 * 60),
            meta_ttl: Duration::from_secs(6 * 60 * 60),
            max_concurrency: 8,
            stream_ttl: Duration::from_secs(5 * 60),
            subtitle_ttl: Duration::from_secs(15 * 60),
            stream_timeout: Duration::from_secs(5),
            catalog_timeout: Duration::from_secs(15),
            max_catalog_jobs: 256,
            failure_backoff: Duration::ZERO,
        }
    }
}

/// Manual `Display`/`Debug` (S4/S6): every string payload is
/// redacted at formatting time, so even a directly-constructed
/// variant carrying a config-token URL cannot leak it into logs/UI.
/// Construction sites additionally store redacted echo values.
pub enum ServiceError {
    /// The supplied addon URL is not an acceptable https (or localhost
    /// http) base/manifest URL.
    InvalidUrl(String),
    /// The fetched manifest is not valid JSON, or fails validation.
    InvalidManifest(String),
    /// The addon answered with a non-success HTTP status.
    HttpStatus(u16),
    /// Transport-level failure (DNS, TLS, timeout, …).
    Network(String),
    /// The addon response exceeded the transport size ceiling.
    ResponseTooLarge,
    /// The addon response was not the expected JSON shape.
    InvalidResponse(String),
    NotFound(String),
    ExtensionNotFound(String),
    ExtensionDisabled(String),
    /// The extension does not declare the requested capability.
    Unsupported(String),
    /// A manifest id that is already installed arrived from a
    /// different origin. Identity is `(id, origin)`, so the newcomer
    /// must not silently inherit the installed addon's enabled state,
    /// settings, or transport URL. Origins are shown redacted (host
    /// only — config tokens live in the path, never the origin).
    /// Callers that have shown this to the user and gotten an explicit
    /// yes may retry via `install_extension_replacing`.
    IdentityConflict {
        id: String,
        existing_origin: String,
        new_origin: String,
    },
    /// A refresh fetched a manifest that escalates beyond what the
    /// user consented to at install (added resources, `adult`/`p2p`/
    /// `configurationRequired` turned on, origin/id change), an
    /// unbound same-origin reinstall tried to accept such an
    /// escalation silently (EXT-3), or a bound install fetched a
    /// manifest that differs from the previewed one (EXT-1). The
    /// stored manifest is unchanged; `changes` lists each escalation
    /// for display. Previewing the new manifest and confirming the
    /// bound install (install sheet) is the consent path.
    ReconsentRequired {
        changes: Vec<String>,
    },
    Database(DbError),
    Internal(String),
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(msg) => write!(f, "invalid addon URL: {}", redact_text(msg)),
            Self::InvalidManifest(msg) => {
                write!(f, "invalid addon manifest: {}", redact_text(msg))
            }
            Self::HttpStatus(status) => write!(f, "addon returned HTTP {status}"),
            Self::Network(msg) => write!(f, "addon request failed: {}", redact_text(msg)),
            Self::ResponseTooLarge => f.write_str("addon response too large"),
            Self::InvalidResponse(msg) => {
                write!(f, "invalid addon response: {}", redact_text(msg))
            }
            Self::NotFound(msg) => write!(f, "not found: {}", redact_text(msg)),
            Self::ExtensionNotFound(id) => {
                write!(f, "extension not installed: {}", redact_text(id))
            }
            Self::ExtensionDisabled(id) => {
                write!(f, "extension is disabled: {}", redact_text(id))
            }
            Self::Unsupported(msg) => write!(f, "unsupported: {}", redact_text(msg)),
            Self::IdentityConflict {
                id,
                existing_origin,
                new_origin,
            } => write!(
                f,
                "extension `{}` is already installed from {}; \
                 refusing to replace it with the same id from {}",
                redact_text(id),
                redact_text(existing_origin),
                redact_text(new_origin)
            ),
            Self::ReconsentRequired { changes } => write!(
                f,
                "extension update needs renewed consent: {}",
                changes
                    .iter()
                    .map(|change| redact_text(change))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            Self::Database(error) => f.write_str(&redact_text(&error.to_string())),
            Self::Internal(msg) => write!(f, "internal error: {}", redact_text(msg)),
        }
    }
}

impl fmt::Debug for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Same shape as the derived impl, payloads redacted (S4).
        macro_rules! tuple {
            ($name:literal, $value:expr) => {
                f.debug_tuple($name).field(&redact_text($value)).finish()
            };
        }
        match self {
            Self::InvalidUrl(msg) => tuple!("InvalidUrl", msg),
            Self::InvalidManifest(msg) => tuple!("InvalidManifest", msg),
            Self::HttpStatus(status) => f.debug_tuple("HttpStatus").field(status).finish(),
            Self::Network(msg) => tuple!("Network", msg),
            Self::ResponseTooLarge => f.write_str("ResponseTooLarge"),
            Self::InvalidResponse(msg) => tuple!("InvalidResponse", msg),
            Self::NotFound(msg) => tuple!("NotFound", msg),
            Self::ExtensionNotFound(id) => tuple!("ExtensionNotFound", id),
            Self::ExtensionDisabled(id) => tuple!("ExtensionDisabled", id),
            Self::Unsupported(msg) => tuple!("Unsupported", msg),
            Self::IdentityConflict {
                id,
                existing_origin,
                new_origin,
            } => f
                .debug_struct("IdentityConflict")
                .field("id", &redact_text(id))
                .field("existing_origin", &redact_text(existing_origin))
                .field("new_origin", &redact_text(new_origin))
                .finish(),
            Self::ReconsentRequired { changes } => f
                .debug_struct("ReconsentRequired")
                .field(
                    "changes",
                    &changes.iter().map(|c| redact_text(c)).collect::<Vec<_>>(),
                )
                .finish(),
            Self::Database(error) => f
                .debug_tuple("Database")
                .field(&redact_text(&error.to_string()))
                .finish(),
            Self::Internal(msg) => tuple!("Internal", msg),
        }
    }
}

impl std::error::Error for ServiceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            _ => None,
        }
    }
}

impl From<DbError> for ServiceError {
    fn from(error: DbError) -> Self {
        Self::Database(error)
    }
}

impl From<AddonError> for ServiceError {
    /// The error boundary: `AddonError` is already token-free at
    /// construction (V5/F2), and nothing crosses into a
    /// `ServiceError` (and from there into UI rows/logs) without
    /// redaction again. Never map a raw `Display` here.
    fn from(error: AddonError) -> Self {
        match error {
            AddonError::InvalidBaseUrl(msg) => ServiceError::InvalidUrl(redact_text(&msg)),
            AddonError::Egress(e) => ServiceError::InvalidUrl(redact_text(&e.to_string())),
            AddonError::HttpStatus(status) => ServiceError::HttpStatus(status),
            AddonError::Http(e) => ServiceError::Network(redact_text(&e.to_string())),
            AddonError::ResponseTooLarge => ServiceError::ResponseTooLarge,
            AddonError::InvalidJson(e) => {
                ServiceError::InvalidResponse(redact_text(&e.to_string()))
            }
            other => ServiceError::InvalidManifest(redact_text(&other.to_string())),
        }
    }
}

/// An installed extension: its DB record plus the parsed manifest
/// (`None` only for legacy records stored without manifest JSON —
/// reinstalling fixes those).
#[derive(Clone)]
pub struct ExtensionInfo {
    pub record: InstalledExtension,
    pub manifest: Option<Manifest>,
    /// Why this extension is disabled, when the reason is its
    /// `behaviorHints` (`adult` / `p2p` / `configurationRequired`
    /// addons install disabled until the user opts in). `None` when
    /// enabled, or when the user disabled a hint-free addon.
    pub disabled_reason: Option<String>,
    /// The manifest declares a configure page
    /// (`behaviorHints.configurable`); noted so the UI can offer
    /// configuration instead of a bare enable toggle.
    pub configurable: bool,
}

impl fmt::Debug for ExtensionInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // S4: the DB record carries token-bearing manifest/transport
        // URLs and raw manifest JSON; never derive-print it. URLs are
        // redacted, manifest JSON is presence-only, and `Manifest`'s
        // own Debug is already redacted (lighthouse-addon).
        let record = &self.record;
        f.debug_struct("ExtensionInfo")
            .field("id", &redact_text(&record.id))
            .field("name", &redact_text(&record.name))
            .field("version", &redact_text(&record.version))
            .field(
                "manifest_url",
                &record
                    .manifest_url
                    .as_deref()
                    .map(lighthouse_addon::redact_url),
            )
            .field(
                "transport_url",
                &record
                    .transport_url
                    .as_deref()
                    .map(lighthouse_addon::redact_url),
            )
            .field("manifest_json_present", &record.manifest_json.is_some())
            .field("enabled", &record.enabled)
            .field("installed_at", &record.installed_at)
            .field("updated_at", &record.updated_at)
            .field("manifest", &self.manifest)
            .field(
                "disabled_reason",
                &self.disabled_reason.as_deref().map(redact_text),
            )
            .field("configurable", &self.configurable)
            .finish()
    }
}

impl ExtensionInfo {
    pub fn id(&self) -> &str {
        &self.record.id
    }
    pub fn name(&self) -> &str {
        &self.record.name
    }
    pub fn version(&self) -> &str {
        &self.record.version
    }
    pub fn enabled(&self) -> bool {
        self.record.enabled
    }
    pub fn description(&self) -> Option<&str> {
        self.manifest
            .as_ref()
            .and_then(|m| m.description.as_deref())
    }
}

/// A fetched-but-not-installed update for an installed extension
/// (EXT-6): the reconsent recovery path. Produced by
/// [`MetadataService::preview_extension_update`] from the *stored*
/// manifest URL, which is never exposed here (it may embed a config
/// token) — the caller shows `manifest` + `changes`, and only an
/// explicit [`MetadataService::confirm_extension_update`] carrying
/// `consent_fingerprint` installs it. Fetching/previewing (or
/// resubmitting refresh) never confirms anything (EXT-5).
#[derive(Clone, PartialEq)]
pub struct ExtensionUpdatePreview {
    /// The installed extension this update belongs to.
    pub extension_id: String,
    /// The fetched manifest, exactly as previewed.
    pub manifest: Manifest,
    /// Escalations beyond the consent on file (empty when the
    /// update is within consent and plain refresh would accept it).
    pub changes: Vec<String>,
    /// Consent fingerprint of `manifest`; pass back to
    /// [`MetadataService::confirm_extension_update`].
    pub consent_fingerprint: String,
}

impl fmt::Debug for ExtensionUpdatePreview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // S4: no URL is carried, and every string is redacted anyway;
        // `Manifest`'s own Debug is already redacted (lighthouse-addon).
        f.debug_struct("ExtensionUpdatePreview")
            .field("extension_id", &redact_text(&self.extension_id))
            .field("manifest", &self.manifest)
            .field(
                "changes",
                &self
                    .changes
                    .iter()
                    .map(|c| redact_text(c))
                    .collect::<Vec<_>>(),
            )
            .field("consent_fingerprint", &self.consent_fingerprint)
            .finish()
    }
}

/// What to fetch from installed catalogs. All fields optional; extras
/// are only sent to catalogs that declare support for them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogQuery {
    /// Restrict to one content kind (`None` = every catalog kind).
    pub kind: Option<MediaKind>,
    /// Search text. When set, only catalogs supporting the `search`
    /// extra are queried; when unset, search-required catalogs are
    /// skipped.
    pub search: Option<String>,
    /// Genre filter; catalogs without `genre` support are skipped,
    /// as are catalogs whose declared `genre` options do not contain
    /// it (case/whitespace-insensitively — the declared spelling is
    /// what is sent and cached under). A catalog declaring `genre`
    /// with no options accepts the value as-is.
    pub genre: Option<String>,
    /// Pagination offset, sent as the `skip` extra where supported.
    pub skip: u32,
    /// Restrict the fetch to exactly one addon catalog (Team 21
    /// §1b): the load-more path. Non-target extensions/catalogs
    /// are filtered out during planning, *before* the
    /// `max_catalog_jobs` cap, so they are never queried, never
    /// counted against the cap, and never appear in the over-cap
    /// summary. A target that is disabled, uninstalled, outside
    /// its declared resource scope, or unsatisfiable under the
    /// other filters simply yields no row for it (the pager
    /// reports that as a vanished catalog); a target addon whose
    /// manifest/transport is broken yields its one error row.
    pub only: Option<CatalogKey>,
}

impl CatalogQuery {
    pub fn browse() -> Self {
        Self::default()
    }
    pub fn search(query: impl Into<String>) -> Self {
        Self {
            search: Some(query.into()),
            ..Self::default()
        }
    }
    /// Same query at a pagination offset (`skip` extra; only sent to
    /// catalogs declaring `skip` support).
    pub fn with_skip(mut self, skip: u32) -> Self {
        self.skip = skip;
        self
    }
    /// Same query restricted to one addon catalog (see
    /// [`Self::only`]).
    pub fn only_catalog(mut self, key: CatalogKey) -> Self {
        self.only = Some(key);
        self
    }
    /// The query for `row`'s next page, preserving kind/search/
    /// genre and targeting exactly `row`'s catalog
    /// ([`Self::only`]), or `None` when the row does not advertise
    /// one (catalog without `skip` support, error row, or empty
    /// page). Merge the result with
    /// [`CatalogPage::merge_next_page`]: an empty or
    /// all-duplicate page terminates pagination there.
    pub fn next_page(&self, row: &CatalogRow) -> Option<Self> {
        row.next_skip.map(|skip| {
            self.clone()
                .with_skip(skip)
                .only_catalog(CatalogKey::of_row(row))
        })
    }
}

/// One catalog item with its source tracked, so details can be fetched
/// from the addon that produced it.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogEntry {
    pub addon_id: String,
    pub addon_name: String,
    /// Catalog (type, id) this entry came from.
    pub catalog_kind: String,
    pub catalog_id: String,
    /// Raw addon type string of the item itself (e.g. `movie`, `tv`).
    pub addon_kind: String,
    /// Raw addon item id, exactly as the addon sent it.
    pub external_id: String,
    pub item: MediaItem,
}

/// One catalog's result. `error` is set (and `entries` empty) when that
/// addon/catalog failed; other rows are unaffected.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogRow {
    pub addon_id: String,
    pub addon_name: String,
    pub catalog_kind: String,
    pub catalog_id: String,
    pub catalog_name: String,
    /// Deduplicated by media ID within the row (first wins), in
    /// response order.
    pub entries: Vec<CatalogEntry>,
    pub error: Option<String>,
    pub from_cache: bool,
    /// Pagination offset this row was fetched at.
    pub skip: u32,
    /// Offset for the next page (`skip` + raw entries returned), when
    /// the catalog declares `skip` support and this page was
    /// non-empty. A candidate, not a promise: the next page may be
    /// empty or all duplicates, which is the termination signal.
    pub next_skip: Option<u32>,
    /// Extra arguments the catalog declares (`search`/`genre`/`skip`
    /// with their options), so the UI can offer exactly the filters
    /// this catalog supports instead of guessing.
    pub extra: Vec<CatalogExtraDef>,
}

impl CatalogRow {
    pub fn has_next_page(&self) -> bool {
        self.next_skip.is_some()
    }
    /// Whether another page may exist. A candidate, not a promise:
    /// the addon protocol carries no total/`hasMore`, so this only
    /// means the last page was non-empty from a `skip`-supporting
    /// catalog. It becomes exact (false) once a merged page is empty
    /// or contributes no new entries — see [`Self::append_page`].
    pub fn has_more(&self) -> bool {
        self.has_next_page()
    }
    /// Exact unique-entry total, when proven: this row was
    /// accumulated from offset 0 (directly or via
    /// [`Self::append_page`]), is not an error row, and pagination
    /// terminated. `None` while more pages may exist, for error
    /// rows, and for a lone page fetched at a non-zero offset (the
    /// earlier pages are not held, so no honest total exists).
    pub fn total(&self) -> Option<usize> {
        if self.error.is_some() || self.has_more() || self.skip != 0 {
            None
        } else {
            Some(self.entries.len())
        }
    }
    /// Merge the next page of this same catalog into this row
    /// (load-more). Entries deduplicate by media ID across pages,
    /// first wins, order preserved; returns how many were new.
    ///
    /// Termination: a successful page adding no new entries (empty,
    /// or a skip-ignoring addon repeating itself) clears
    /// `next_skip`, so pagination cannot loop forever. A failed page
    /// (or a row from a different addon/catalog) changes nothing:
    /// accumulated entries stay and `next_skip` remains retryable.
    /// Deadline and job-cap behaviour are the fetch's, unchanged —
    /// each page is an ordinary [`CatalogQuery::next_page`] call.
    pub fn append_page(&mut self, next: CatalogRow) -> usize {
        if next.error.is_some()
            || next.addon_id != self.addon_id
            || next.catalog_kind != self.catalog_kind
            || next.catalog_id != self.catalog_id
        {
            return 0;
        }
        let mut seen: HashSet<MediaId> = self.entries.iter().map(|e| e.item.id.clone()).collect();
        let mut added = 0;
        for entry in next.entries {
            if seen.insert(entry.item.id.clone()) {
                self.entries.push(entry);
                added += 1;
            }
        }
        self.from_cache = self.from_cache && next.from_cache;
        if !next.extra.is_empty() {
            self.extra = next.extra;
        }
        self.next_skip = if added > 0 { next.next_skip } else { None };
        added
    }
    /// Declared options for one extra (e.g. `genre`), if any.
    pub fn extra_options(&self, name: &str) -> Option<&[String]> {
        // Extra names match case-insensitively everywhere in the
        // metadata layer (a manifest declaring `Genre` is the same
        // extra `declared_genres` already reports); a duplicate
        // extra that declares options wins over an option-less one.
        self.extra
            .iter()
            .filter(|e| e.name.eq_ignore_ascii_case(name))
            .find_map(|e| e.options.as_deref())
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CatalogPage {
    pub rows: Vec<CatalogRow>,
}

impl CatalogPage {
    pub fn entries(&self) -> impl Iterator<Item = &CatalogEntry> {
        self.rows.iter().flat_map(|row| row.entries.iter())
    }
    pub fn errors(&self) -> Vec<CatalogError> {
        self.rows
            .iter()
            .filter_map(|row| {
                row.error.as_ref().map(|message| CatalogError {
                    addon_id: row.addon_id.clone(),
                    addon_name: row.addon_name.clone(),
                    catalog_kind: row.catalog_kind.clone(),
                    catalog_id: row.catalog_id.clone(),
                    catalog_name: row.catalog_name.clone(),
                    message: message.clone(),
                })
            })
            .collect()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.iter().all(|row| row.entries.is_empty())
    }
    /// Whether any row may have another page (see
    /// [`CatalogRow::has_more`]).
    pub fn has_more(&self) -> bool {
        self.rows.iter().any(CatalogRow::has_more)
    }
    /// Exact total unique entries across rows, only when every
    /// row's total is proven (see [`CatalogRow::total`]).
    pub fn total(&self) -> Option<usize> {
        self.rows.iter().map(CatalogRow::total).sum()
    }
    /// Merge a fetched next page into this page, row by row
    /// (matched by addon + catalog identity; see
    /// [`CatalogRow::append_page`]). Rows with no counterpart here
    /// are ignored, so a catalog appearing mid-pagination does not
    /// silently join an accumulated page. Returns new entries added.
    pub fn merge_next_page(&mut self, next: CatalogPage) -> usize {
        let mut added = 0;
        for next_row in next.rows {
            if let Some(row) = self.rows.iter_mut().find(|row| {
                row.addon_id == next_row.addon_id
                    && row.catalog_kind == next_row.catalog_kind
                    && row.catalog_id == next_row.catalog_id
            }) {
                added += row.append_page(next_row);
            }
        }
        added
    }
}

/// A per-catalog failure, flattened for search results / UI notices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogError {
    pub addon_id: String,
    pub addon_name: String,
    pub catalog_kind: String,
    pub catalog_id: String,
    pub catalog_name: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchResults {
    /// Deduplicated by [`MediaId`] (IMDb ids dedup across addons),
    /// best-matching copy wins (CS-6), then deterministically
    /// re-ranked by title-match tier (see
    /// `crate::discovery::TitleMatch`); original fan-out order
    /// breaks ties within a tier.
    pub entries: Vec<CatalogEntry>,
    pub errors: Vec<CatalogError>,
}

/// A catalog page plus per-row cache freshness, aligned by index
/// with `page.rows`. The additive way to label stale-served rows
/// without changing [`CatalogRow`]'s shape.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CatalogPageReport {
    pub page: CatalogPage,
    pub freshness: Vec<CacheFreshness>,
}

/// How a catalog call may spend network: complete fan-out,
/// paint-early at a soft deadline, or cache-only (SWR first paint).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatalogMode {
    Complete,
    Partial(Duration),
    CacheOnly,
}

/// Paint-early catalog result ([`MetadataService::catalogs_partial`]):
/// the page as far as it got by the soft deadline, plus the row
/// indices still in flight. A pending row carries its stale cached
/// copy when one exists (labelled stale in `report.freshness`, so
/// Home paints real tiles instantly), otherwise a `"still loading"`
/// placeholder row. Pending is **not** a failure: no health outcome
/// is recorded for it and callers must not count it in error
/// summaries — re-querying (the complete call) is how the row
/// lands, exactly like `streams_partial`'s `Pending` outcomes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PartialCatalogPageReport {
    pub report: CatalogPageReport,
    /// Indices into `report.page.rows` still in flight at the soft
    /// deadline, ascending. Empty for a complete page.
    pub pending_rows: Vec<usize>,
}

impl PartialCatalogPageReport {
    pub fn is_partial(&self) -> bool {
        !self.pending_rows.is_empty()
    }
    /// The pending rows themselves, in page order.
    pub fn pending(&self) -> impl Iterator<Item = &CatalogRow> {
        self.pending_rows
            .iter()
            .filter_map(|&index| self.report.page.rows.get(index))
    }
}

/// Details plus their cache freshness (fresh vs stale-served).
#[derive(Debug, Clone, PartialEq)]
pub struct DetailReport {
    pub result: DetailResult,
    pub freshness: CacheFreshness,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DetailResult {
    pub addon_id: String,
    pub external_id: String,
    /// Requested ID (the library key) plus any differing ID the
    /// response claimed, kept as a diagnostic alias only. The item
    /// and episodes in `details` are already keyed by the requested
    /// ID, so favorites/progress never orphan on an alias.
    pub identity: MediaIdentity,
    pub details: MediaDetails,
    /// Playback hints preserved from the meta response (M-1):
    /// `behaviorHints.defaultVideoId` (which may differ from
    /// `external_id` — e.g. TMDB `tmdb:603` -> `tt0133093`),
    /// raw video IDs, availability, exclusive streams. Play must
    /// query `playback.play_target_id()`, never assume the meta
    /// ID is the stream ID.
    pub playback: DetailsPlaybackHints,
    /// Cast/director/writer/runtime/logo (M-4), sanitized.
    pub extras: DetailExtras,
    /// Seasons derived from the episodes, in number order.
    pub seasons: Vec<Season>,
    pub from_cache: bool,
}

impl DetailResult {
    /// Stream-query target for Play with no episode selected:
    /// declared `defaultVideoId`, else the sole listed video,
    /// else `None` (numbered episodes are picked individually;
    /// callers may then fall back to `external_id` only when no
    /// hints were declared at all).
    pub fn play_target_id(&self) -> Option<&str> {
        self.playback.play_target_id()
    }
}

pub(crate) struct Inner {
    /// Per-addon egress clients, built internally via
    /// `build_client_for_base` and cached by `(origin, trust class)`.
    /// A confirmed-local grant is scoped to that addon's base host by
    /// the client's resolver/redirect policy, so it cannot widen what
    /// another (public) addon may reach. There is no public
    /// `with_client` constructor to bypass this.
    clients: Mutex<HashMap<(String, bool), AddonClient>>,
    pub(crate) db: Arc<Mutex<Database>>,
    pub(crate) config: MetadataServiceConfig,
    pub(crate) semaphore: Semaphore,
    /// Singleflight gates for in-flight catalog/meta fetches, keyed
    /// by cache key. Concurrent callers for the same key (Home +
    /// search + background refresh racing) coalesce: one leader
    /// fetches and populates the DB cache, waiters re-check the
    /// cache instead of issuing duplicate requests. Bounded by
    /// keys currently in flight — the last holder removes its
    /// entry (see [`InflightGate`]), including on cancellation.
    inflight: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Catalogs that recently failed, by cache key: when, and why.
    failures: Mutex<HashMap<String, (std::time::Instant, String)>>,
}

/// RAII share of one singleflight gate; dropping the last share
/// removes the map entry so `inflight` never accumulates.
pub(crate) struct InflightGate {
    inner: Arc<Inner>,
    key: String,
    pub(crate) gate: Arc<tokio::sync::Mutex<()>>,
}

impl Drop for InflightGate {
    fn drop(&mut self) {
        let mut inflight = self
            .inner
            .inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if Arc::strong_count(&self.gate) == 2
            && inflight
                .get(&self.key)
                .is_some_and(|gate| Arc::ptr_eq(gate, &self.gate))
        {
            inflight.remove(&self.key);
        }
    }
}

impl Inner {
    pub(crate) fn client_for_base(
        &self,
        base: &Url,
        class: TrustClass,
    ) -> Result<AddonClient, ServiceError> {
        let key = (origin_of(base), class == TrustClass::ConfirmedLocal);
        let mut clients = self
            .clients
            .lock()
            .map_err(|_| ServiceError::Internal("client cache lock poisoned".into()))?;
        if let Some(client) = clients.get(&key) {
            return Ok(client.clone());
        }
        let client = build_client_for_base(base, class)?;
        clients.insert(key, client.clone());
        Ok(client)
    }
}

/// Clone-cheap handle; all state is shared behind an `Arc`.
#[derive(Clone)]
pub struct MetadataService {
    pub(crate) inner: Arc<Inner>,
}

impl std::fmt::Debug for MetadataService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetadataService")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

impl MetadataService {
    /// Service over an owned database, default config, hardened client.
    pub fn new(db: Database) -> Result<Self, ServiceError> {
        Self::with_config(db, MetadataServiceConfig::default())
    }

    pub fn with_config(db: Database, config: MetadataServiceConfig) -> Result<Self, ServiceError> {
        Self::with_shared_db(Arc::new(Mutex::new(db)), config)
    }

    /// Service over a database shared with other layers (the app's
    /// library/settings code), so everything sees one connection.
    /// Runs the startup cache purge (best-effort: a purge failure is
    /// logged redacted, never blocks startup).
    pub fn with_shared_db(
        db: Arc<Mutex<Database>>,
        config: MetadataServiceConfig,
    ) -> Result<Self, ServiceError> {
        let service = Self::from_parts(db, config);
        if let Err(e) = service.purge_caches() {
            tracing::warn!(error = %redact_text(&e.to_string()), "startup cache purge failed");
        }
        Ok(service)
    }

    /// Deliberately private: there is no public `with_client`
    /// constructor, so an arbitrary caller-supplied client cannot skip
    /// the transport/egress policy. Every public constructor builds
    /// the hardened per-trust-class egress clients itself.
    fn from_parts(db: Arc<Mutex<Database>>, config: MetadataServiceConfig) -> Self {
        let config = config.sanitized();
        Self {
            inner: Arc::new(Inner {
                clients: Mutex::new(HashMap::new()),
                db,
                semaphore: Semaphore::new(config.max_concurrency),
                inflight: Mutex::new(HashMap::new()),
                failures: Mutex::new(HashMap::new()),
                config,
            }),
        }
    }

    /// The shared database handle, for layers that also need it.
    pub fn database(&self) -> Arc<Mutex<Database>> {
        self.inner.db.clone()
    }

    /// Forget recent catalog failures, so an explicit retry really asks.
    pub fn retry_failed_catalogs(&self) {
        if let Ok(mut failures) = self.inner.failures.lock() {
            failures.clear();
        }
    }

    fn recent_failure(&self, cache_key: &str) -> Option<String> {
        let backoff = self.inner.config.failure_backoff;
        if backoff.is_zero() {
            return None;
        }
        let failures = self.inner.failures.lock().ok()?;
        failures
            .get(cache_key)
            .filter(|(at, _)| at.elapsed() < backoff)
            .map(|(_, message)| message.clone())
    }

    fn note_catalog_answer(&self, cache_key: &str, failure: Option<&str>) {
        let backoff = self.inner.config.failure_backoff;
        if backoff.is_zero() {
            return;
        }
        if let Ok(mut failures) = self.inner.failures.lock() {
            if failures.len() >= 1024 {
                failures.retain(|_, (at, _)| at.elapsed() < backoff);
            }
            match failure {
                Some(message) => {
                    let entry = (std::time::Instant::now(), message.to_owned());
                    failures.insert(cache_key.to_owned(), entry);
                }
                None => {
                    failures.remove(cache_key);
                }
            }
        }
    }

    pub fn config(&self) -> MetadataServiceConfig {
        self.inner.config
    }

    /// Startup cache hygiene: delete expired `cached_metadata` rows,
    /// then evict oldest-first until the cache is within the 64 MiB
    /// bound ([`CACHED_METADATA_MAX_BYTES`]). Called automatically
    /// (best-effort) by every constructor; also callable explicitly.
    /// Returns how many rows were deleted.
    pub fn purge_caches(&self) -> Result<usize, ServiceError> {
        Ok(self
            .lock_db()?
            .purge_cache_to_byte_limit(now_secs(), CACHED_METADATA_MAX_BYTES)?)
    }

    pub(crate) fn lock_db(&self) -> Result<MutexGuard<'_, Database>, ServiceError> {
        self.inner
            .db
            .lock()
            .map_err(|_| ServiceError::Internal("database lock poisoned".into()))
    }

    /// This caller's share of the singleflight gate for
    /// `cache_key`; lock `gate` before fetching and re-check the
    /// DB cache once held (a leader may have just populated it).
    pub(crate) fn inflight_gate(&self, cache_key: &str) -> InflightGate {
        Self::inflight_gate_for(&self.inner, cache_key)
    }

    pub(crate) fn inflight_gate_for(inner: &Arc<Inner>, cache_key: &str) -> InflightGate {
        let gate = {
            let mut inflight = inner
                .inflight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Arc::clone(
                inflight
                    .entry(cache_key.to_owned())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        InflightGate {
            inner: Arc::clone(inner),
            key: cache_key.to_owned(),
            gate,
        }
    }

    // ---- Extension lifecycle -------------------------------------------

    /// Consent fingerprint of a previewed manifest: a SHA-256 over
    /// everything the install consent covers — identity (id, name,
    /// version), effective resource scope (names, content types, ID
    /// prefixes), manifest types/ID prefixes, catalogs and their
    /// extras, `behaviorHints`, config fields (key/kind/title/
    /// required/options — never `default` values, which may be
    /// secrets and are not consent), and `addonCatalogs`.
    /// Declaration order does not matter, and the string/object
    /// resource forms fingerprint by effective scope, so restating
    /// the same scope does not churn the fingerprint. The preview
    /// layer computes this from the manifest it showed the user and
    /// carries it (with the previewed id) into
    /// [`Self::install_extension_bound`].
    pub fn manifest_consent_fingerprint(manifest: &Manifest) -> String {
        manifest_consent_fingerprint(manifest)
    }

    /// Install (or reinstall/upgrade) an extension from a manifest URL
    /// (`https://host/path/manifest.json`) or a base URL
    /// (`https://host/path`). The manifest is fetched, validated, and
    /// stored raw.
    ///
    /// Identity is `(manifest id, origin)`: if that id is already
    /// installed from a *different* origin, this refuses with
    /// [`ServiceError::IdentityConflict`] and changes nothing — the
    /// newcomer inherits neither the enabled state, the settings, nor
    /// the transport URL. Same-origin reinstalls preserve the enabled
    /// state and original install time, but only within the consent
    /// already given (EXT-3): a reinstall that adds resources or
    /// turns on `adult`/`p2p`/`configurationRequired` — or whose
    /// stored manifest cannot be read to verify consent — refuses
    /// with [`ServiceError::ReconsentRequired`] and changes nothing,
    /// exactly like refresh. New installs start enabled unless
    /// `behaviorHints` require opt-in, in which case they start
    /// disabled with [`ExtensionInfo::disabled_reason`] set.
    ///
    /// This entry point is *unbound*: nothing ties the fetched
    /// manifest to one the user previewed, so user-facing install
    /// flows must use [`Self::install_extension_bound`] instead.
    pub async fn install_extension(&self, url: &str) -> Result<ExtensionInfo, ServiceError> {
        self.install_inner(url, InstallMode::RefuseConflict, None)
            .await
    }

    /// Install bound to a previewed manifest (EXT-1): the confirm
    /// fetch must answer with the previewed identity
    /// (`expected_id`) and consent scope
    /// (`expected_consent_fingerprint`, from
    /// [`Self::manifest_consent_fingerprint`] over the previewed
    /// manifest). A host that varies its manifest between preview
    /// and confirm — different id, wider resources, flipped hints,
    /// changed catalogs/config — is refused with
    /// [`ServiceError::ReconsentRequired`] and nothing is persisted;
    /// the caller fetches a fresh preview. Because the user just
    /// consented to this exact manifest, a same-origin reinstall
    /// escalation is accepted here (unlike the unbound path), but
    /// newly-on `adult`/`p2p`/`configurationRequired` hints still
    /// force the extension disabled until explicit opt-in (EXT-3).
    pub async fn install_extension_bound(
        &self,
        url: &str,
        expected_id: &str,
        expected_consent_fingerprint: &str,
    ) -> Result<ExtensionInfo, ServiceError> {
        self.install_inner(
            url,
            InstallMode::RefuseConflict,
            Some((expected_id, expected_consent_fingerprint)),
        )
        .await
    }

    /// Install, explicitly replacing a same-id extension from a
    /// different origin. This is the consent path after
    /// [`ServiceError::IdentityConflict`]: the old identity is fully
    /// forgotten first (record, settings, and cached metadata purged),
    /// and the replacement starts fresh — enabled state is *not*
    /// inherited, only the new manifest's `behaviorHints` decide.
    /// Unbound like [`Self::install_extension`]; user-facing flows
    /// must use [`Self::install_extension_replacing_bound`].
    pub async fn install_extension_replacing(
        &self,
        url: &str,
    ) -> Result<ExtensionInfo, ServiceError> {
        self.install_inner(url, InstallMode::ReplaceConflict, None)
            .await
    }

    /// [`Self::install_extension_replacing`] bound to the previewed
    /// manifest (EXT-1): the expected-id/fingerprint check runs
    /// before anything is purged, so confirming "replace A" can
    /// never forget A and install a flipped B alongside it.
    pub async fn install_extension_replacing_bound(
        &self,
        url: &str,
        expected_id: &str,
        expected_consent_fingerprint: &str,
    ) -> Result<ExtensionInfo, ServiceError> {
        self.install_inner(
            url,
            InstallMode::ReplaceConflict,
            Some((expected_id, expected_consent_fingerprint)),
        )
        .await
    }

    async fn install_inner(
        &self,
        url: &str,
        mode: InstallMode,
        expected: Option<(&str, &str)>,
    ) -> Result<ExtensionInfo, ServiceError> {
        let (base, raw, manifest) = self.fetch_manifest(url).await?;
        // EXT-1: bind consent to the preview before touching the DB.
        // A mismatch changes nothing — in particular the replace path
        // has not purged the old identity yet.
        if let Some((expected_id, expected_fingerprint)) = expected {
            if manifest.id != expected_id
                || manifest_consent_fingerprint(&manifest) != expected_fingerprint
            {
                return Err(ServiceError::ReconsentRequired {
                    changes: vec![format!(
                        "manifest changed since preview (previewed extension \
                         `{}`, fetched `{}`); fetch a fresh preview to consent \
                         to what would install now",
                        redact_text(expected_id),
                        redact_text(&manifest.id)
                    )],
                });
            }
        }
        let now = now_secs();
        // CS-3: identity check + write under ONE database-lock
        // acquisition. The fetch above stays outside the lock (no
        // lifecycle operation blocks on the network), but from here
        // the install is atomic against concurrent installs,
        // uninstalls, and enable toggles — all of which take the same
        // lock. Two same-id installs from different origins therefore
        // serialize: the second observes the first's record and gets
        // IdentityConflict instead of silently overwriting it. The
        // install linearizes at this write, so state read here (e.g.
        // enabled, for a same-origin reinstall) is current, not a
        // pre-fetch snapshot.
        let record = {
            let db = self.lock_db()?;
            let existing = db
                .list_installed_extensions()?
                .into_iter()
                .find(|record| record.id == manifest.id);
            let same_origin = existing
                .as_ref()
                .is_some_and(|e| record_origin(e).as_deref() == Some(origin_of(&base).as_str()));
            if let Some(existing) = &existing {
                if !same_origin {
                    match mode {
                        InstallMode::RefuseConflict => {
                            return Err(ServiceError::IdentityConflict {
                                // Stored redacted: the app displays these
                                // fields directly, and an origin may carry
                                // a token subdomain (S3/S6). Raw origins
                                // are used only for identity comparison.
                                id: redact_text(&manifest.id),
                                existing_origin: record_origin(existing)
                                    .map(|origin| redact_text(&origin))
                                    .unwrap_or_else(|| "<unknown>".to_owned()),
                                new_origin: lighthouse_addon::redact_origin(&base),
                            });
                        }
                        InstallMode::ReplaceConflict => {
                            // Forget the old identity completely before the
                            // new one lands: no settings/cache inheritance.
                            db.uninstall_extension(&manifest.id)?;
                        }
                    }
                }
            }
            let preserve = if same_origin { existing.as_ref() } else { None };
            let mut enabled =
                preserve.map_or_else(|| hint_disabled_reason(&manifest).is_none(), |e| e.enabled);
            if let Some(existing) = preserve {
                // EXT-3: a same-origin reinstall is held to the same
                // consent gate as refresh. Escalation beyond the
                // stored manifest is accepted only when this install
                // is bound to a preview of the fetched manifest
                // (checked above, so bound == previewed exactly);
                // unbound, it refuses and the record is untouched.
                // Newly-on adult/p2p/configurationRequired hints
                // force disabled even when previewed — enabling them
                // is a separate explicit opt-in, never inherited
                // from the pre-escalation record.
                let stored = extension_info(existing.clone()).manifest;
                match stored {
                    Some(stored) if stored.id == manifest.id => {
                        let escalations = consent_escalations(&stored, &manifest);
                        if !escalations.is_empty() && expected.is_none() {
                            return Err(ServiceError::ReconsentRequired {
                                changes: escalations,
                            });
                        }
                        if hints_newly_on(&stored, &manifest) {
                            enabled = false;
                        }
                    }
                    // Consent on file cannot be verified (corrupt/
                    // legacy stored manifest, CS-2): unbound
                    // reinstall fails closed; bound reinstall may
                    // proceed on the preview's consent, but the hint
                    // gate applies in full — no prior opt-in can be
                    // proven, so none is inherited.
                    _ => {
                        if expected.is_none() {
                            return Err(ServiceError::ReconsentRequired {
                                changes: vec!["stored manifest is missing or unreadable, so \
                                     existing consent cannot be verified; reinstall \
                                     from a preview to reconsent"
                                    .to_owned()],
                            });
                        }
                        if hint_disabled_reason(&manifest).is_some() {
                            enabled = false;
                        }
                    }
                }
            }
            let record = InstalledExtension {
                id: manifest.id.clone(),
                name: manifest.name.clone(),
                version: manifest.version.clone(),
                manifest_url: Some(manifest_url(&base).to_string()),
                transport_url: Some(base.to_string()),
                manifest_json: Some(raw.to_string()),
                enabled,
                installed_at: preserve.map_or(now, |e| e.installed_at),
                updated_at: now,
            };
            db.install_extension(&record)?;
            record
        };
        tracing::info!(addon = %redact_text(&record.id), version = %redact_text(&record.version), "extension installed");
        Ok(extension_info_with(record, Some(manifest)))
    }

    /// Fetch + validate a manifest from a user-supplied base/manifest
    /// URL. Shared by install and refresh.
    async fn fetch_manifest(
        &self,
        url: &str,
    ) -> Result<(Url, serde_json::Value, Manifest), ServiceError> {
        let (base, class) = validate_addon_base(url)?;
        let client = self.inner.client_for_base(&base, class)?;
        let raw: serde_json::Value = fetch_addon_json(&client, &manifest_url(&base), class)
            .await
            .map_err(|e| match e {
                AddonError::InvalidJson(err) => ServiceError::InvalidManifest(format!(
                    "not valid JSON: {}",
                    redact_text(&err.to_string())
                )),
                other => ServiceError::from(other),
            })?;
        let manifest = Manifest::deserialize(&raw)
            .map_err(|e| ServiceError::InvalidManifest(redact_text(&e.to_string())))?;
        manifest
            .validate_with_class(class)
            .map_err(ServiceError::from)?;
        validate_manifest_artwork(&manifest, &base, class)?;
        Ok((base, raw, manifest))
    }

    /// [`Self::fetch_manifest`] for an already-installed extension
    /// (refresh / update preview / confirm), recording the outcome
    /// against `id`: these are explicit user-initiated probes, so
    /// they always run (never gated by degraded state) and a
    /// success is a manual recovery that clears the failure
    /// streak. A fetched manifest claiming a different id is an
    /// invalid-manifest failure for the installed identity, never
    /// a success credited to it. Install deliberately does not
    /// record: identity is only established by the fetch itself,
    /// so crediting the fetched id could write one origin's
    /// health onto another's record before the identity check.
    async fn fetch_manifest_recorded(
        &self,
        id: &str,
        url: &str,
    ) -> Result<(Url, serde_json::Value, Manifest), ServiceError> {
        match self.fetch_manifest(url).await {
            Ok((base, raw, manifest)) => {
                let outcome = if manifest.id == id {
                    HealthOutcome::Success
                } else {
                    HealthOutcome::Failure(ExtensionErrorKind::InvalidManifest)
                };
                self.record_extension_health(id, outcome);
                Ok((base, raw, manifest))
            }
            Err(e) => {
                if let Some(kind) = service_error_kind(&e) {
                    self.record_extension_health(id, HealthOutcome::Failure(kind));
                }
                Err(e)
            }
        }
    }

    /// The stored manifest URL for `id` (never exposed to callers:
    /// it may embed a config token), or the lifecycle error that
    /// applies when there is no such extension/URL.
    fn stored_manifest_url(&self, id: &str) -> Result<String, ServiceError> {
        let info = self
            .get_extension(id)?
            .ok_or_else(|| ServiceError::ExtensionNotFound(redact_text(id)))?;
        info.record
            .manifest_url
            .clone()
            .or_else(|| info.record.transport_url.clone())
            .ok_or_else(|| {
                ServiceError::Unsupported(format!(
                    "extension `{}` has no manifest URL",
                    redact_text(id)
                ))
            })
    }

    /// Re-fetch an installed extension's manifest from its stored URL
    /// (upgrade in place, preserving enabled state) — but only within
    /// the consent already given. If the fetched manifest escalates
    /// (added/widened resources, ID prefixes, catalogs or catalog
    /// extras such as `search`, config fields, addon catalogs, a
    /// name change, or any `behaviorHints` flag newly on; id or
    /// origin change — EXT-4), this returns
    /// [`ServiceError::ReconsentRequired`] and the stored
    /// manifest/record are left exactly as they were. Resubmitting
    /// refresh (or an unbound reinstall) is never confirmation
    /// (EXT-5): the consent path is
    /// [`Self::preview_extension_update`] +
    /// [`Self::confirm_extension_update`], which needs no URL from
    /// the user (EXT-6). A stored manifest that is
    /// missing/unreadable (legacy or corrupt record) also requires
    /// reconsent: consent that cannot be verified is never assumed,
    /// so refresh fails closed. If the extension is uninstalled
    /// while the fetch is in flight, the refresh fails with
    /// [`ServiceError::ExtensionNotFound`] rather than resurrecting
    /// it.
    pub async fn refresh_extension(&self, id: &str) -> Result<ExtensionInfo, ServiceError> {
        let url = self.stored_manifest_url(id)?;
        let (base, raw, manifest) = self.fetch_manifest_recorded(id, &url).await?;

        // CS-3: re-read + consent-check + write under ONE
        // database-lock acquisition, against the record as it is
        // *now*, not the pre-fetch snapshot. An uninstall landing
        // mid-fetch therefore wins (ExtensionNotFound, no
        // resurrection), an enable toggle landing mid-fetch is
        // preserved, and consent is compared against the manifest
        // currently stored — so a concurrent replace from a
        // different origin is refused by the origin check instead
        // of being silently overwritten by a stale refresh. The
        // fetch itself stays outside the lock.
        let record = {
            let db = self.lock_db()?;
            let current = db
                .list_installed_extensions()?
                .into_iter()
                .find(|record| record.id == id)
                .ok_or_else(|| ServiceError::ExtensionNotFound(redact_text(id)))?;
            let current = extension_info(current);

            let changes = update_escalations(id, &current, &base, &manifest);
            if !changes.is_empty() {
                return Err(ServiceError::ReconsentRequired { changes });
            }

            let record = InstalledExtension {
                id: manifest.id.clone(),
                name: manifest.name.clone(),
                version: manifest.version.clone(),
                manifest_url: Some(manifest_url(&base).to_string()),
                transport_url: Some(base.to_string()),
                manifest_json: Some(raw.to_string()),
                enabled: current.record.enabled,
                installed_at: current.record.installed_at,
                updated_at: now_secs(),
            };
            db.install_extension(&record)?;
            record
        };
        tracing::info!(addon = %redact_text(&record.id), version = %redact_text(&record.version), "extension refreshed");
        Ok(extension_info_with(record, Some(manifest)))
    }

    /// Preview the update an installed extension's stored URL
    /// currently serves (EXT-6): fetch it, diff it against the
    /// consent on file, and return the manifest + escalation list
    /// for display — persisting nothing. This is the reachable
    /// reconsent path after [`Self::refresh_extension`] refuses:
    /// the stored URL (which may embed a config token) is used
    /// internally and never returned, so the user is never asked to
    /// retype a URL the UI deliberately never shows. Previewing is
    /// not consent (EXT-5); only
    /// [`Self::confirm_extension_update`] with the preview's
    /// fingerprint installs the update.
    pub async fn preview_extension_update(
        &self,
        id: &str,
    ) -> Result<ExtensionUpdatePreview, ServiceError> {
        let url = self.stored_manifest_url(id)?;
        let (base, _raw, manifest) = self.fetch_manifest_recorded(id, &url).await?;
        // Diff against the record as it is now, not the pre-fetch
        // snapshot (same rule as refresh, CS-3).
        let current = self
            .get_extension(id)?
            .ok_or_else(|| ServiceError::ExtensionNotFound(redact_text(id)))?;
        Ok(ExtensionUpdatePreview {
            extension_id: id.to_owned(),
            changes: update_escalations(id, &current, &base, &manifest),
            consent_fingerprint: manifest_consent_fingerprint(&manifest),
            manifest,
        })
    }

    /// Confirm a previewed update (EXT-6): re-fetch from the stored
    /// URL and install it only if it is still exactly the manifest
    /// the user previewed (`expected_consent_fingerprint` from
    /// [`Self::preview_extension_update`], same id, same origin).
    /// A host that flips its manifest between preview and confirm
    /// is refused with [`ServiceError::ReconsentRequired`] and
    /// nothing changes — confirmation is bound to the preview,
    /// never a blind resubmit (EXT-5). Escalations the preview
    /// listed are consented by this call, but newly-on
    /// `adult`/`p2p`/`configurationRequired` hints still force the
    /// extension disabled until explicit opt-in; otherwise the
    /// enabled state and install time are preserved.
    pub async fn confirm_extension_update(
        &self,
        id: &str,
        expected_consent_fingerprint: &str,
    ) -> Result<ExtensionInfo, ServiceError> {
        let url = self.stored_manifest_url(id)?;
        let (base, raw, manifest) = self.fetch_manifest_recorded(id, &url).await?;
        if manifest.id != id
            || manifest_consent_fingerprint(&manifest) != expected_consent_fingerprint
        {
            return Err(ServiceError::ReconsentRequired {
                changes: vec![format!(
                    "manifest changed since preview (extension `{}`, fetched `{}`); \
                     preview the update again to consent to what would install now",
                    redact_text(id),
                    redact_text(&manifest.id)
                )],
            });
        }
        // CS-3: re-read + origin-check + write under one DB lock,
        // against the current record (uninstall mid-fetch wins, an
        // enable toggle mid-fetch is preserved, a concurrent
        // different-origin replace is never overwritten).
        let record = {
            let db = self.lock_db()?;
            let current = db
                .list_installed_extensions()?
                .into_iter()
                .find(|record| record.id == id)
                .ok_or_else(|| ServiceError::ExtensionNotFound(redact_text(id)))?;
            let current = extension_info(current);
            if record_origin(&current.record).as_deref() != Some(origin_of(&base).as_str()) {
                return Err(ServiceError::ReconsentRequired {
                    changes: vec![format!(
                        "origin changed from {} to {}; preview the update again",
                        record_origin(&current.record)
                            .map(|origin| redact_text(&origin))
                            .unwrap_or_else(|| "<unknown>".to_owned()),
                        lighthouse_addon::redact_origin(&base)
                    )],
                });
            }
            // The preview consented to the escalations, but the
            // hint gate is a separate opt-in: newly-on gated hints
            // (or an unreadable stored manifest, where no prior
            // opt-in can be proven) force disabled.
            let gated = match &current.manifest {
                Some(stored) if stored.id == id => hints_newly_on(stored, &manifest),
                _ => hint_disabled_reason(&manifest).is_some(),
            };
            let record = InstalledExtension {
                id: manifest.id.clone(),
                name: manifest.name.clone(),
                version: manifest.version.clone(),
                manifest_url: Some(manifest_url(&base).to_string()),
                transport_url: Some(base.to_string()),
                manifest_json: Some(raw.to_string()),
                enabled: current.record.enabled && !gated,
                installed_at: current.record.installed_at,
                updated_at: now_secs(),
            };
            db.install_extension(&record)?;
            record
        };
        tracing::info!(addon = %redact_text(&record.id), version = %redact_text(&record.version), "extension update confirmed");
        Ok(extension_info_with(record, Some(manifest)))
    }

    /// All installed extensions, oldest install first.
    pub fn list_extensions(&self) -> Result<Vec<ExtensionInfo>, ServiceError> {
        let records = self.lock_db()?.list_installed_extensions()?;
        Ok(records.into_iter().map(extension_info).collect())
    }

    pub fn get_extension(&self, id: &str) -> Result<Option<ExtensionInfo>, ServiceError> {
        Ok(self
            .list_extensions()?
            .into_iter()
            .find(|info| info.record.id == id))
    }

    /// Recorded health for one extension (`None` = never checked,
    /// or not installed): last success/failure, consecutive
    /// failures, and the closed category of the last failure.
    /// Written by the fan-out paths (see `crate::health`); this is
    /// the read side for management UI. Recording never toggles
    /// `enabled` — degraded addons stay enabled and recover via
    /// probe, they are only deprioritized/skipped between probes.
    pub fn extension_health(&self, id: &str) -> Result<Option<ExtensionHealth>, ServiceError> {
        Ok(self.lock_db()?.get_extension_health(id)?)
    }

    /// Best-effort health recording for single-addon paths
    /// (details, refresh/update probes). Never fails the caller:
    /// a poisoned DB lock or write error is logged redacted inside
    /// `crate::health::record` / here and dropped.
    pub(crate) fn record_extension_health(&self, id: &str, outcome: HealthOutcome) {
        match self.lock_db() {
            Ok(db) => record_health(&db, id, outcome, now_secs()),
            Err(e) => {
                tracing::warn!(
                    addon = %redact_text(id),
                    error = %redact_text(&e.to_string()),
                    "extension health record skipped"
                );
            }
        }
    }

    /// Enable/disable. Returns `false` if not installed. Disabled
    /// extensions are excluded from catalog/search/detail queries.
    pub fn set_extension_enabled(&self, id: &str, enabled: bool) -> Result<bool, ServiceError> {
        Ok(self
            .lock_db()?
            .set_extension_enabled(id, enabled, now_secs())?)
    }

    /// Uninstall: record, settings, and every cached-metadata row the
    /// addon produced are purged. Returns `false` if it was not
    /// installed.
    pub fn uninstall_extension(&self, id: &str) -> Result<bool, ServiceError> {
        Ok(self.lock_db()?.uninstall_extension(id)?)
    }

    // ---- Catalogs & search ----------------------------------------------

    /// Fetch every applicable catalog from every enabled extension,
    /// bounded by `max_catalog_jobs` planned jobs and one total
    /// `catalog_timeout` deadline (see [`MetadataServiceConfig`]).
    /// Per-catalog failures — including deadline cut-offs and the
    /// over-cap summary — land in that row's `error` while other
    /// rows are preserved; this only returns `Err` for local
    /// failures (e.g. the database). A row whose refetch fails but
    /// which has a stale cache entry (within
    /// [`STALE_SERVE_WINDOW_SECS`] past freshness) serves that entry
    /// with `from_cache = true` instead of an error; use
    /// [`Self::catalogs_report`] to label it stale.
    pub async fn catalogs(&self, query: &CatalogQuery) -> Result<CatalogPage, ServiceError> {
        Ok(self.catalogs_report(query).await?.page)
    }

    /// [`Self::catalogs`] with per-row [`CacheFreshness`].
    pub async fn catalogs_report(
        &self,
        query: &CatalogQuery,
    ) -> Result<CatalogPageReport, ServiceError> {
        Ok(self
            .catalogs_inner(query, CatalogMode::Complete)
            .await?
            .report)
    }

    /// Cache-first Home paint (stale-while-revalidate, first
    /// half): return immediately from the DB cache only — fresh
    /// and stale-within-window rows paint labelled by freshness,
    /// rows with no usable cache come back as named
    /// `pending_rows` placeholders. **No network is touched**, so
    /// Home is never empty-or-waiting when a previous session
    /// cached anything. Follow with [`Self::catalogs_swr`] (or a
    /// plain [`Self::catalogs_report`]) to refresh in the
    /// background; singleflight coalesces that refresh with any
    /// identical in-flight fetch.
    pub async fn catalogs_cached(
        &self,
        query: &CatalogQuery,
    ) -> Result<PartialCatalogPageReport, ServiceError> {
        self.catalogs_inner(query, CatalogMode::CacheOnly).await
    }

    /// Stale-while-revalidate in one call: the cache-first page
    /// (see [`Self::catalogs_cached`]) plus a background refresh
    /// task the caller owns. Paint the returned page now; when
    /// the handle resolves, repaint with the refreshed report.
    /// Dropping/aborting the handle cancels the refresh (nothing
    /// is cached for abandoned fetches). When every row is fresh
    /// (`pending_rows` empty) the refresh still runs but resolves
    /// from cache with no network. Requires a tokio runtime.
    pub async fn catalogs_swr(
        &self,
        query: &CatalogQuery,
    ) -> Result<
        (
            PartialCatalogPageReport,
            tokio::task::JoinHandle<Result<CatalogPageReport, ServiceError>>,
        ),
        ServiceError,
    > {
        let cached = self.catalogs_cached(query).await?;
        let service = self.clone();
        let query = query.clone();
        let refresh = tokio::spawn(async move { service.catalogs_report(&query).await });
        Ok((cached, refresh))
    }

    /// Paint-early [`Self::catalogs`]: return at `soft_deadline`
    /// with whatever rows have landed (fresh-cache and fast-addon
    /// rows paint immediately); rows still in flight are named in
    /// [`PartialCatalogPageReport::pending_rows`] instead of
    /// holding the screen behind the slowest addon until the hard
    /// `catalog_timeout`. Their fetches are abandoned (nothing is
    /// cached for them, no health outcome is recorded — the addon
    /// may yet answer) and the hard deadline still bounds each
    /// fetch inside the soft window. A pending row with a stale
    /// cached copy paints that copy, labelled stale.
    pub async fn catalogs_partial(
        &self,
        query: &CatalogQuery,
        soft_deadline: Duration,
    ) -> Result<PartialCatalogPageReport, ServiceError> {
        self.catalogs_inner(query, CatalogMode::Partial(soft_deadline))
            .await
    }

    async fn catalogs_inner(
        &self,
        query: &CatalogQuery,
        mode: CatalogMode,
    ) -> Result<PartialCatalogPageReport, ServiceError> {
        let soft_deadline = match mode {
            CatalogMode::Partial(soft) => Some(soft),
            CatalogMode::Complete | CatalogMode::CacheOnly => None,
        };
        let search = clean(query.search.as_deref());
        let genre = clean(query.genre.as_deref());
        let now = now_secs();
        // Health snapshot for degraded gating (one query for the
        // whole fan-out; fails open — see `crate::health`).
        let health_gate = match self.lock_db() {
            Ok(db) => HealthGate::load(&db),
            Err(_) => HealthGate::default(),
        };

        // Plan rows in deterministic order; jobs fill their slot later.
        enum Plan {
            Done(CatalogRow),
            Job(CatalogJob),
        }

        let mut plans: Vec<Plan> = Vec::new();
        // Global planned-jobs cap (F-AGG1, CS-4): first
        // `max_catalog_jobs` planned rows in plan order are kept —
        // catalog jobs and per-extension error rows alike, so 300
        // broken extensions cannot retain 300 rows under a cap of
        // 8. The rest are counted and reported as one summary
        // error row after planning, keeping retained rows bounded.
        let cap = self.inner.config.max_catalog_jobs;
        let mut planned_jobs = 0usize;
        let mut over_cap = 0usize;
        let mut first_over_cap: Option<CatalogRow> = None;
        for info in self.list_extensions()?.into_iter().filter(|i| i.enabled()) {
            // Targeted query (§1b): a non-target extension is not
            // planned at all — not even its broken-manifest error
            // row — so it cannot consume the jobs cap or inflate
            // the over-cap summary of a single-catalog fetch.
            if let Some(only) = &query.only {
                if info.record.id != only.addon_id {
                    continue;
                }
            }
            let Some(manifest) = &info.manifest else {
                let row = error_row(
                    &info,
                    "",
                    "",
                    "(no stored manifest)",
                    "extension has no stored manifest; reinstall it".into(),
                );
                if admit_planned_row(
                    &mut planned_jobs,
                    &mut over_cap,
                    &mut first_over_cap,
                    cap,
                    || row.clone(),
                ) {
                    plans.push(Plan::Done(row));
                }
                continue;
            };
            let (base, class) = match info.record.transport_url.as_deref() {
                Some(raw) => match validate_addon_base(raw) {
                    Ok(pair) => pair,
                    Err(e) => {
                        let row =
                            error_row(&info, "", "", "(invalid transport URL)", e.to_string());
                        if admit_planned_row(
                            &mut planned_jobs,
                            &mut over_cap,
                            &mut first_over_cap,
                            cap,
                            || row.clone(),
                        ) {
                            plans.push(Plan::Done(row));
                        }
                        continue;
                    }
                },
                None => {
                    let row = error_row(
                        &info,
                        "",
                        "",
                        "(no transport URL)",
                        "extension has no transport URL; reinstall it".into(),
                    );
                    if admit_planned_row(
                        &mut planned_jobs,
                        &mut over_cap,
                        &mut first_over_cap,
                        cap,
                        || row.clone(),
                    ) {
                        plans.push(Plan::Done(row));
                    }
                    continue;
                }
            };
            let namespace = provider_namespace(&manifest.id);
            for catalog in &manifest.catalogs {
                // Targeted query (§1b): sibling catalogs of the
                // target addon are filtered before the jobs cap
                // for the same reason as non-target extensions.
                if let Some(only) = &query.only {
                    if catalog.kind != only.catalog_kind || catalog.id != only.catalog_id {
                        continue;
                    }
                }
                // CS-1: only query catalogs inside the declared
                // `catalog` resource scope. A meta-only addon listing
                // catalogs, or a catalog kind outside the scope a
                // refresh left unchanged, is never fetched — the
                // catalogs list alone is not consent to query it
                // (search text included).
                if !manifest.supports("catalog", &catalog.kind, None) {
                    continue;
                }
                if let Some(kind) = query.kind {
                    // A catalog kind we cannot map (e.g. Anime
                    // Kitsu's `anime`, whose items are movie/series)
                    // is not excluded: its entries are kind-filtered
                    // at mapping time instead. Only a catalog known
                    // to be a different kind is skipped.
                    if let Some(catalog_kind) = media_kind_from_addon(&catalog.kind) {
                        if catalog_kind != kind {
                            continue;
                        }
                    }
                }
                let search_extra = declared_extra(catalog, "search");
                if search.is_some() && search_extra.is_none() {
                    continue;
                }
                // Genre plan: `(declared extra name, value to send)`.
                // `None` plan under a genre query skips the catalog:
                // either it declares no `genre` extra, or it declares
                // options and the requested genre is not among them.
                // Sending it anyway is verified harmful in the wild:
                // TMDB overloads `genre` for Year/Language/Trending
                // catalogs (options `2026…`/`English…`/`Day|Week`), so
                // `genre=Action` there is a bogus filter; Anime Kitsu
                // answers an unknown genre with an *unfiltered* page
                // that would masquerade as filtered; YouTube channels
                // match genre case-sensitively (`animation` → 0 rows,
                // declared `Animation` → 100), so the declared
                // spelling is sent (and keys the cache).
                let genre_plan: Option<(&str, &str)> = match genre {
                    Some(requested) => match canonical_genre(catalog, requested) {
                        Some(plan) => Some(plan),
                        None => continue,
                    },
                    None => None,
                };
                // Skip catalogs whose required extras we cannot satisfy
                // (this is what excludes search-required catalogs from
                // browsing, and internal catalogs like Kitsu's
                // `lastVideosIds`-required one from everything).
                let satisfiable = catalog.extra.iter().filter(|e| e.is_required).all(|e| {
                    if e.name.eq_ignore_ascii_case("search") {
                        search.is_some()
                    } else if e.name.eq_ignore_ascii_case("genre") {
                        genre_plan.is_some()
                    } else {
                        e.name.eq_ignore_ascii_case("skip")
                    }
                });
                if !satisfiable {
                    continue;
                }
                if !admit_planned_row(
                    &mut planned_jobs,
                    &mut over_cap,
                    &mut first_over_cap,
                    cap,
                    || {
                        error_row(
                            &info,
                            &catalog.kind,
                            &catalog.id,
                            catalog.display_name(),
                            String::new(), // message filled in below
                        )
                    },
                ) {
                    continue;
                }
                // CS-7: the offset actually fetched. A catalog that
                // does not declare `skip` is never sent one, so its
                // row, job, and cache key all record 0 — reporting
                // `query.skip` would mislabel page 0 as a later page
                // and fragment the cache per requested offset.
                let skip_extra = declared_extra(catalog, "skip");
                let supports_skip = skip_extra.is_some();
                let effective_skip = if supports_skip { query.skip } else { 0 };
                // Extra names are sent exactly as declared (`Search`,
                // `Genre`, `Skip`): the addon parses by its own
                // declared name, so lowercasing on the wire could
                // silently un-filter/un-paginate the response.
                let mut extras: Vec<(&str, &str)> = Vec::with_capacity(3);
                if let (Some(search), Some(extra)) = (search, search_extra) {
                    extras.push((extra.name.as_str(), search));
                }
                if let Some((name, value)) = genre_plan {
                    extras.push((name, value));
                }
                let skip = effective_skip.to_string();
                if effective_skip > 0 {
                    if let Some(extra) = skip_extra {
                        extras.push((extra.name.as_str(), &skip));
                    }
                }
                // Client construction failure degrades to an error
                // row in the slot already counted against the cap.
                let client = match self.inner.client_for_base(&base, class) {
                    Ok(client) => client,
                    Err(e) => {
                        plans.push(Plan::Done(error_row(
                            &info,
                            &catalog.kind,
                            &catalog.id,
                            catalog.display_name(),
                            e.to_string(),
                        )));
                        continue;
                    }
                };
                plans.push(Plan::Job(CatalogJob {
                    addon_id: info.record.id.clone(),
                    addon_name: info.record.name.clone(),
                    namespace: namespace.clone(),
                    url: catalog_url(&base, &catalog.kind, &catalog.id, &extras),
                    cache_key: catalog_cache_key(
                        &info.record.id,
                        &base,
                        catalog,
                        search,
                        // Canonical (declared) genre spelling, so
                        // `drama`/`Drama` share one cache entry.
                        genre_plan.map(|(_, value)| value),
                        effective_skip,
                    ),
                    skip: effective_skip,
                    supports_skip,
                    kind_filter: query.kind,
                    catalog: catalog.clone(),
                    class,
                    client,
                }));
            }
        }

        if let Some(mut row) = first_over_cap {
            row.error = Some(format!(
                "{over_cap} catalog(s) not queried: catalog fan-out cap of {} planned jobs reached",
                self.inner.config.max_catalog_jobs
            ));
            plans.push(Plan::Done(row));
        }

        // Cache-first: fresh entries resolve without any network
        // task. Stale entries (past freshness, within the stale
        // window — the DB row's hard expiry) still schedule a
        // refetch, but are kept as the fallback if it fails.
        let mut rows: Vec<Option<(CatalogRow, CacheFreshness)>> = Vec::with_capacity(plans.len());
        // Misses carry their stale fallback row, if any.
        let mut misses: Vec<CatalogMiss> = Vec::new();
        // Addons already granted their one recovery-probe job in
        // this fan-out (degraded gating, `crate::health`).
        let mut probed: HashSet<String> = HashSet::new();
        {
            let db = self.lock_db()?;
            for (index, plan) in plans.into_iter().enumerate() {
                match plan {
                    Plan::Done(row) => rows.push(Some((row, CacheFreshness::NotServed))),
                    Plan::Job(job) => {
                        rows.push(None);
                        let cached = db
                            .get_cached_metadata(&job.cache_key, now)
                            .ok()
                            .flatten()
                            .map(|payload| unwrap_cached_payload(payload, now))
                            .and_then(|(payload, fresh_until)| {
                                CatalogResponse::deserialize(&payload)
                                    .ok()
                                    .map(|response| (response, fresh_until))
                            });
                        match cached {
                            Some((response, fresh_until)) => {
                                let raw_count = response.metas.len();
                                let (row, mapped) = map_catalog_row(&job, response, true);
                                if raw_count > 0 && mapped == 0 {
                                    // CS-5: a cached all-unmappable
                                    // payload (written before it was
                                    // treated as a failure) is broken
                                    // data, not a fresh/stale row:
                                    // refetch with no fallback.
                                    admit_catalog_miss(
                                        index,
                                        job,
                                        None,
                                        &health_gate,
                                        now,
                                        &mut probed,
                                        &mut rows,
                                        &mut misses,
                                    );
                                } else if fresh_until > now {
                                    // Fresh cache serves even a
                                    // degraded addon: no network is
                                    // spent, so the breaker has
                                    // nothing to protect.
                                    rows[index] = Some((row, CacheFreshness::FreshCache));
                                } else {
                                    admit_catalog_miss(
                                        index,
                                        job,
                                        Some((row, fresh_until)),
                                        &health_gate,
                                        now,
                                        &mut probed,
                                        &mut rows,
                                        &mut misses,
                                    );
                                }
                            }
                            None => admit_catalog_miss(
                                index,
                                job,
                                None,
                                &health_gate,
                                now,
                                &mut probed,
                                &mut rows,
                                &mut misses,
                            ),
                        }
                    }
                }
            }
        }

        // Bounded-concurrency fan-out for the misses, under one
        // total deadline (F-AGG1) mirroring the stream fan-out:
        // queueing for a permit counts against it, so total
        // latency stays bounded by `catalog_timeout` however many
        // jobs were planned. Jobs cut off degrade to error rows;
        // completed/cache-served rows are preserved (partial
        // results, never a failed screen).
        misses.retain_mut(|(index, job, stale)| {
            let Some(message) = self.recent_failure(&job.cache_key) else {
                return true;
            };
            rows[*index] = Some(match stale.take() {
                Some((row, fresh_until)) => (row, CacheFreshness::StaleCache { fresh_until }),
                None => (job_error_row(job, message), CacheFreshness::NotServed),
            });
            false
        });
        let mut leftover_catalog_jobs = None;
        let mut pending_rows: Vec<usize> = Vec::new();
        if mode == CatalogMode::CacheOnly {
            // SWR first paint: misses are pending, never fetched.
            // A stale copy paints now (labelled stale); a row with
            // no cache is a named placeholder, not an error.
            for (index, job, stale) in misses.drain(..) {
                rows[index] = Some(match stale {
                    Some((row, fresh_until)) => (row, CacheFreshness::StaleCache { fresh_until }),
                    None => (
                        job_error_row(&job, "still loading".into()),
                        CacheFreshness::NotServed,
                    ),
                });
                pending_rows.push(index);
            }
        }
        // Per-job health outcomes, aggregated to one recorded
        // outcome per addon after the fan-out (`crate::health`).
        let mut health_outcomes: Vec<(usize, String, HealthOutcome)> = Vec::new();
        if !misses.is_empty() {
            let timeout = self.inner.config.catalog_timeout;
            let deadline = tokio::time::Instant::now() + timeout;
            // Spawn order is permit order, so it decides who can
            // starve whom under the deadline. Two rules, in
            // priority order (stable sort; row order is by index
            // regardless):
            // 1. Deprioritize degraded addons: recovery-probe jobs
            //    spawn after every healthy job, so probes queue
            //    behind healthy work.
            // 2. Interleave addons round-robin by per-addon
            //    occurrence: plan order groups one addon's
            //    catalogs together, so a slow addon installed
            //    first (live 2026-12-28: the TMDB addon's
            //    failing catalogs answer in 9-14 s) would take
            //    every permit and push fast addons — and its own
            //    working catalogs, planned after the failing
            //    ones — past the deadline. Round-robin gives
            //    every addon its first catalogs early; within an
            //    addon, manifest order is preserved.
            let spawn_rank = fair_spawn_ranks(
                &misses
                    .iter()
                    .map(|(_, job, _)| {
                        (
                            job.addon_id.as_str(),
                            health_gate.decision(&job.addon_id, now) == GateDecision::Probe,
                        )
                    })
                    .collect::<Vec<_>>(),
            );
            let mut ranked: Vec<(usize, CatalogMiss)> =
                spawn_rank.into_iter().zip(misses).collect();
            ranked.sort_by_key(|(rank, _)| *rank);
            let misses: Vec<CatalogMiss> = ranked.into_iter().map(|(_, miss)| miss).collect();
            let mut set = JoinSet::new();
            for (index, job, _stale) in &misses {
                let inner = self.inner.clone();
                let url = job.url.clone();
                let cache_key = job.cache_key.clone();
                let index = *index;
                let class = job.class;
                let client = job.client.clone();
                // Whether the fetch actually started before the
                // deadline: a job cut off while still queued for
                // a permit says nothing about the addon and must
                // not record a timeout against it.
                let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let started_flag = started.clone();
                set.spawn(async move {
                    // The gate guard travels back to the join loop
                    // and is dropped only after the leader's cache
                    // write lands; releasing it at task end would
                    // let waiters re-check before the put and
                    // fetch duplicates anyway.
                    let mut flight_guard = None;
                    let result = tokio::time::timeout_at(deadline, async {
                        // Singleflight: coalesce concurrent fetches
                        // of this cache key (Home + search +
                        // background refresh). The gate is taken
                        // before the semaphore so waiters consume
                        // no fan-out permit; once held, a fresh DB
                        // entry means a leader just populated it —
                        // serve that instead of re-fetching. If the
                        // leader failed (no fresh entry), this job
                        // fetches itself, bounded by the deadline.
                        let flight = Self::inflight_gate_for(&inner, &cache_key);
                        let gate = Arc::clone(&flight.gate).lock_owned().await;
                        // Guard first: tuple drops in field order,
                        // so the owned guard's Arc is gone before
                        // `flight`'s last-holder cleanup runs.
                        flight_guard = Some((gate, flight));
                        let now = now_secs();
                        let coalesced = inner.db.lock().ok().and_then(|db| {
                            db.get_cached_metadata(&cache_key, now)
                                .ok()
                                .flatten()
                                .map(|payload| unwrap_cached_payload(payload, now))
                                .and_then(|(payload, fresh_until)| {
                                    (fresh_until > now).then_some(payload)
                                })
                        });
                        if let Some(payload) = coalesced {
                            return Ok((payload, true));
                        }
                        let _permit = inner.semaphore.acquire().await;
                        started_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                        fetch_addon_json_retrying(&client, &url, class, deadline)
                            .await
                            .map(|payload| (payload, false))
                    })
                    .await;
                    (
                        index,
                        started.load(std::sync::atomic::Ordering::Relaxed),
                        result,
                        flight_guard,
                    )
                });
            }
            let mut jobs_by_index: std::collections::HashMap<usize, (CatalogJob, StaleFallback)> =
                misses
                    .into_iter()
                    .map(|(index, job, stale)| (index, (job, stale)))
                    .collect();
            let soft_deadline_at = soft_deadline.map(|soft| tokio::time::Instant::now() + soft);
            loop {
                let joined = match soft_deadline_at {
                    Some(soft_at) => {
                        match tokio::time::timeout_at(soft_at, set.join_next()).await {
                            Ok(joined) => joined,
                            Err(_elapsed) => {
                                // Paint early: abandon in-flight fetches
                                // (dropping the JoinSet aborts them;
                                // nothing cached, no health recorded)
                                // and name the pending rows. A stale
                                // copy paints now, labelled stale; the
                                // re-query replaces it when it lands.
                                let mut pending: Vec<usize> =
                                    jobs_by_index.keys().copied().collect();
                                pending.sort_unstable();
                                for index in pending {
                                    if let Some((job, stale)) = jobs_by_index.remove(&index) {
                                        rows[index] = Some(match stale {
                                            Some((row, fresh_until)) => {
                                                (row, CacheFreshness::StaleCache { fresh_until })
                                            }
                                            None => (
                                                job_error_row(&job, "still loading".into()),
                                                CacheFreshness::NotServed,
                                            ),
                                        });
                                        pending_rows.push(index);
                                    }
                                }
                                break;
                            }
                        }
                    }
                    None => set.join_next().await,
                };
                let Some(joined) = joined else { break };
                // `_flight_guard` drops at the end of this loop
                // iteration, after any cache write below — that is
                // what makes waiter re-checks see the leader's put.
                let (index, started, result, _flight_guard) = match joined {
                    Ok(pair) => pair,
                    Err(e) => {
                        tracing::warn!(error = %redact_text(&e.to_string()), "catalog task failed to join");
                        continue;
                    }
                };
                let Some((job, stale)) = jobs_by_index.remove(&index) else {
                    continue;
                };
                // Any fetch failure serves the stale row when one
                // exists (labelled stale), else the error row.
                let fallback = |message: String| {
                    if started {
                        self.note_catalog_answer(&job.cache_key, Some(&message));
                    }
                    match stale {
                        Some((row, fresh_until)) => {
                            (row, CacheFreshness::StaleCache { fresh_until })
                        }
                        None => (job_error_row(&job, message), CacheFreshness::NotServed),
                    }
                };
                rows[index] = Some(match result {
                    Err(_elapsed) => {
                        if started {
                            health_outcomes.push((
                                index,
                                job.addon_id.clone(),
                                HealthOutcome::Failure(ExtensionErrorKind::Timeout),
                            ));
                        }
                        fallback(format!("no response within {timeout:?}"))
                    }
                    Ok(Ok((payload, coalesced))) => match CatalogResponse::deserialize(&payload) {
                        Ok(response) => {
                            let ttl = effective_ttl(
                                self.inner.config.catalog_ttl,
                                response.cache.cache_max_age,
                            );
                            let raw_count = response.metas.len();
                            let (row, mapped) = map_catalog_row(&job, response, coalesced);
                            // CS-5: a non-empty response whose every
                            // item is unmappable is a broken addon,
                            // not an empty catalog. Treat it as a
                            // fetch failure: serve the stale copy
                            // when one exists (labelled stale), else
                            // an error row — never a blank "Live"
                            // row, and never cached, or the breakage
                            // pins for the whole TTL even after the
                            // addon fixes itself. Genuinely empty
                            // catalogs still cache and serve live.
                            if raw_count > 0 && mapped == 0 {
                                if !coalesced {
                                    health_outcomes.push((
                                        index,
                                        job.addon_id.clone(),
                                        HealthOutcome::Failure(ExtensionErrorKind::InvalidResponse),
                                    ));
                                }
                                fallback(format!(
                                    "invalid catalog response: all {raw_count} item(s) were unmappable"
                                ))
                            } else {
                                // A coalesced waiter spent no
                                // network: no health outcome, no
                                // redundant cache write; the row is
                                // fresh-cache, not Live.
                                if !coalesced {
                                    health_outcomes.push((
                                        index,
                                        job.addon_id.clone(),
                                        HealthOutcome::Success,
                                    ));
                                }
                                self.note_catalog_answer(&job.cache_key, None);
                                if ttl > 0 && !coalesced {
                                    if let Ok(db) = self.lock_db() {
                                        let _ = db.put_cached_metadata(
                                            &job.cache_key,
                                            &wrap_cached_payload(&payload, expiry(now, ttl)),
                                            now,
                                            expiry(
                                                now,
                                                ttl.saturating_add(STALE_SERVE_WINDOW_SECS),
                                            ),
                                        );
                                    }
                                }
                                (
                                    row,
                                    if coalesced {
                                        CacheFreshness::FreshCache
                                    } else {
                                        CacheFreshness::Live
                                    },
                                )
                            }
                        }
                        Err(e) => {
                            if !coalesced {
                                health_outcomes.push((
                                    index,
                                    job.addon_id.clone(),
                                    HealthOutcome::Failure(ExtensionErrorKind::InvalidResponse),
                                ));
                            }
                            fallback(format!(
                                "invalid catalog response: {}",
                                redact_text(&e.to_string())
                            ))
                        }
                    },
                    Ok(Err(e)) => {
                        // Closed kind only; the error text goes to
                        // the row (redacted), never to health.
                        health_outcomes.push((
                            index,
                            job.addon_id.clone(),
                            HealthOutcome::Failure(error_kind(&e)),
                        ));
                        fallback(ServiceError::from(e).to_string())
                    }
                });
            }
            leftover_catalog_jobs = Some(jobs_by_index);
        }

        // A catalog task that panicked never delivered its index;
        // its job is still in `jobs_by_index`. Attribute an error
        // row (or serve its stale copy) instead of letting the row
        // silently vanish from the page (partial stays partial).
        if let Some(jobs) = leftover_catalog_jobs {
            for (index, (job, stale)) in jobs {
                if rows[index].is_none() {
                    rows[index] = Some(match stale {
                        Some((row, fresh_until)) => {
                            (row, CacheFreshness::StaleCache { fresh_until })
                        }
                        None => (
                            job_error_row(&job, "catalog task failed to join".into()),
                            CacheFreshness::NotServed,
                        ),
                    });
                }
            }
        }

        // Record health: one outcome per addon for this fan-out,
        // noted in plan (index) order so the recorded failure
        // category is deterministic. Panicked/leftover jobs above
        // recorded nothing — their outcome is unknown. Best-effort:
        // a health write failure never fails the page.
        if !health_outcomes.is_empty() {
            health_outcomes.sort_by_key(|(index, _, _)| *index);
            let mut collector = OutcomeCollector::default();
            for (_, addon_id, outcome) in &health_outcomes {
                collector.note(addon_id, *outcome);
            }
            match self.lock_db() {
                Ok(db) => collector.flush(&db, now_secs()),
                Err(e) => {
                    tracing::warn!(
                        error = %redact_text(&e.to_string()),
                        "extension health record skipped"
                    );
                }
            }
        }

        // Every planned slot is filled above (done/cache/job/
        // pending/leftover), so flattening cannot shift indices —
        // `pending_rows` indexes the flattened page directly.
        debug_assert!(rows.iter().all(Option::is_some));
        let (rows, freshness): (Vec<CatalogRow>, Vec<CacheFreshness>) =
            rows.into_iter().flatten().unzip();
        pending_rows.sort_unstable();
        Ok(PartialCatalogPageReport {
            report: CatalogPageReport {
                page: CatalogPage { rows },
                freshness,
            },
            pending_rows,
        })
    }

    /// Search every enabled extension's search catalogs, deduplicated
    /// by [`MediaId`] (IMDb ids share a namespace across addons, so the
    /// same title from two addons appears once; the best-matching
    /// copy wins, CS-6, first-seen position kept), then
    /// deterministically re-ranked by title-match tier. Flattened
    /// view of [`Self::search_report`]; use that when the UI needs
    /// the completeness outcome, attributed failures, or freshness.
    pub async fn search(
        &self,
        query: &str,
        kind: Option<MediaKind>,
    ) -> Result<SearchResults, ServiceError> {
        let report = self.search_report(query, kind).await?;
        Ok(SearchResults {
            // Plain search has no library candidates, so every
            // merged entry carries its best-matching addon copy as
            // the details route (CS-6); `filter_map` only guards
            // the type, it never drops a result here.
            entries: report
                .entries
                .into_iter()
                .filter_map(|entry| entry.catalog_entry)
                .collect(),
            errors: report.errors,
        })
    }

    /// [`Self::search`] in the merged report shape (S-3/S-4): exact
    /// outcome (`Complete`/`Empty`/`Partial`/`TotalFailure`/
    /// `NoSearchableCatalogs`), queried/succeeded/failed catalog
    /// counts, attributed retryable failures, and per-source cache
    /// freshness in provenance (a stale-served copy stays labelled
    /// stale). No library candidates are merged in — that is
    /// [`Self::search_with_library`] — so `in_library` is always
    /// false. A blank query fans out nowhere and returns the
    /// default (`Unknown`-outcome) result.
    pub async fn search_report(
        &self,
        query: &str,
        kind: Option<MediaKind>,
    ) -> Result<MergedSearchResults, ServiceError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(MergedSearchResults::default());
        }
        let rows = self.search_catalog_rows(query, kind).await?;
        Ok(merge_search_rows(query, Vec::new(), rows))
    }

    /// The search fan-out shared by [`Self::search_report`] and
    /// [`Self::search_with_library`]: catalog rows paired with
    /// their per-row freshness from [`Self::catalogs_report`]
    /// (aligned by index there), unflattened so
    /// [`merge_search_rows`] can attribute failures and label
    /// stale-served provenance exactly (S-1/S-4).
    async fn search_catalog_rows(
        &self,
        query: &str,
        kind: Option<MediaKind>,
    ) -> Result<Vec<(CatalogRow, CacheFreshness)>, ServiceError> {
        let report = self
            .catalogs_report(&CatalogQuery {
                kind,
                search: Some(query.to_owned()),
                ..CatalogQuery::default()
            })
            .await?;
        Ok(report.page.rows.into_iter().zip(report.freshness).collect())
    }

    /// Search with the user's library merged in: favorites,
    /// collection items, and titles with playback progress for
    /// `profile` (bounded by [`MAX_LIBRARY_SEARCH_CANDIDATES`])
    /// appear alongside addon results, in-library first within a
    /// title-match tier, deduplicated by [`MediaId`] with every
    /// source retained in provenance (see
    /// [`merge_search_rows`]); tier and display item come from
    /// the best-matching copy across library and addons (CS-6),
    /// and the result carries the exact search outcome, catalog
    /// counts, attributed failures, and per-source freshness
    /// (S-3/S-4) — stale-served addon copies stay labelled stale.
    /// Library-only results carry no
    /// `catalog_entry`: their addon may be uninstalled, and the UI
    /// must not pretend details are fetchable. There is no
    /// whole-library listing in `lighthouse-db`, so titles that are
    /// merely persisted (viewed details, never favorited/collected/
    /// played) are not local candidates.
    pub async fn search_with_library(
        &self,
        profile: &Profile,
        query: &str,
        kind: Option<MediaKind>,
    ) -> Result<MergedSearchResults, ServiceError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(MergedSearchResults::default());
        }
        let local_items = self.library_candidates(profile, kind)?;
        // Rows unflattened, freshness attached: the merge retains
        // each addon's provenance (duplicates included), tiers
        // from the best-matching copy across library and addons
        // (CS-6, no re-tier pass needed), and reports the exact
        // outcome/counts/failures (S-3/S-4).
        let rows = self.search_catalog_rows(query, kind).await?;
        Ok(merge_search_rows(query, local_items, rows))
    }

    /// [`Self::search_with_library`] from what is already on this computer:
    /// the library, earlier answers to the same search, and every title of
    /// the saved catalogs that matches. No request is made, so this can be
    /// shown while the catalogs are still searching.
    pub async fn search_saved(
        &self,
        profile: &Profile,
        query: &str,
    ) -> Result<MergedSearchResults, ServiceError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(MergedSearchResults::default());
        }
        let local_items = self.library_candidates(profile, None)?;
        let answered = CatalogQuery {
            search: Some(query.to_owned()),
            ..CatalogQuery::default()
        };
        let browse = CatalogQuery::browse();
        let (answered, browse) = tokio::join!(
            self.catalogs_cached(&answered),
            self.catalogs_cached(&browse)
        );
        let mut rows = Vec::new();
        for (page, all) in [(answered?, true), (browse?, false)] {
            let report = page.report;
            for (mut row, freshness) in report.page.rows.into_iter().zip(report.freshness) {
                if !all {
                    row.entries.retain(|entry| {
                        let item = &entry.item;
                        crate::known::any_name(&item.id.external_id, &item.title, |name| {
                            title_has_words(name, query)
                        })
                    });
                }
                if row.error.is_none() && !row.entries.is_empty() {
                    rows.push((row, freshness));
                }
            }
        }
        Ok(merge_search_rows(query, local_items, rows))
    }

    fn library_candidates(
        &self,
        profile: &Profile,
        kind: Option<MediaKind>,
    ) -> Result<Vec<MediaItem>, ServiceError> {
        let db = self.lock_db()?;
        let mut items: Vec<MediaItem> = Vec::new();
        let mut seen: HashSet<MediaId> = HashSet::new();
        let mut push = |item: MediaItem, items: &mut Vec<MediaItem>| {
            if items.len() < MAX_LIBRARY_SEARCH_CANDIDATES
                && kind.is_none_or(|k| item.kind == k)
                && seen.insert(item.id.clone())
            {
                items.push(item);
            }
        };
        for item in db.list_favorites(profile.id)? {
            push(item, &mut items);
        }
        for collection in db.list_collections(profile.id)? {
            if items.len() >= MAX_LIBRARY_SEARCH_CANDIDATES {
                break;
            }
            for item in db.list_collection_items(collection.id)? {
                push(item, &mut items);
            }
        }
        for entry in db.list_all_playback_progress(profile.id)? {
            push(entry.media, &mut items);
        }
        Ok(items)
    }

    // ---- Details ---------------------------------------------------------

    /// Fetch full details (with seasons/episodes for series) for a
    /// catalog entry, from the addon that produced it. Cached in
    /// `cached_metadata`; the item/seasons/episodes are also persisted
    /// to the library tables.
    pub async fn details(&self, entry: &CatalogEntry) -> Result<DetailResult, ServiceError> {
        Ok(self.details_report(entry).await?.result)
    }

    /// [`Self::details`] with cache freshness, so a stale-served
    /// result (refetch failed, saved copy shown) can be labelled.
    pub async fn details_report(&self, entry: &CatalogEntry) -> Result<DetailReport, ServiceError> {
        self.details_inner(
            &entry.addon_id,
            &entry.addon_kind,
            &entry.external_id,
            Some(&entry.item),
        )
        .await
    }

    /// [`Self::details`] addressed directly by addon + kind + raw id.
    pub async fn details_by_id(
        &self,
        addon_id: &str,
        kind: MediaKind,
        external_id: &str,
    ) -> Result<DetailResult, ServiceError> {
        let kind_str = match kind {
            MediaKind::Movie => "movie",
            MediaKind::Series | MediaKind::Episode => "series",
            MediaKind::Channel => "channel",
        };
        Ok(self
            .details_inner(addon_id, kind_str, external_id, None)
            .await?
            .result)
    }

    /// Store the item, seasons, and episodes that differ from the saved rows.
    pub(crate) fn persist_details(
        &self,
        requested_id: &MediaId,
        details: &MediaDetails,
        seasons: &[Season],
        now: i64,
    ) -> Result<(), ServiceError> {
        // Persist for library/favorites/progress foreign keys, under
        // the requested ID via the alias-aware upsert.
        //
        // F-DB2, bounded further: writes are diff-based. Only the
        // item/seasons/episodes that differ from the stored rows
        // are upserted, so a repeat view — cache hit or refetch —
        // of a 10,000-episode series whose data is unchanged does
        // zero single-row transactions instead of 10,000, and a
        // one-episode change costs one upsert, not all of them.
        // (A single wrapping transaction is still not possible
        // from here: `lighthouse-db` exposes no transaction API
        // composable with its repository methods, and
        // `upsert_episode` starts its own transaction, so an outer
        // `BEGIN` would fail per episode. If a composable tx API
        // lands, wrap this block in it. Episodes/seasons that
        // vanished upstream are not deleted — no per-episode
        // delete API exists, and deleting the item would cascade
        // into favorites/progress.)
        let db = self.lock_db()?;
        if db.get_media_item(requested_id)?.as_ref() != Some(&details.item) {
            db.upsert_media_item_for_request(requested_id, &details.item, now)?;
        }
        let stored_seasons: HashMap<u32, Season> = db
            .list_seasons(requested_id)?
            .into_iter()
            .map(|season| (season.number, season))
            .collect();
        for season in seasons {
            if stored_seasons.get(&season.number) != Some(season) {
                db.upsert_season(season)?;
            }
        }
        let stored_episodes: HashMap<(u32, u32), lighthouse_core::Episode> = db
            .list_episodes(requested_id)?
            .into_iter()
            .map(|episode| ((episode.season_number, episode.episode_number), episode))
            .collect();
        for episode in &details.episodes {
            if stored_episodes.get(&(episode.season_number, episode.episode_number))
                != Some(episode)
            {
                db.upsert_episode(episode)?;
            }
        }
        Ok(())
    }

    async fn details_inner(
        &self,
        addon_id: &str,
        kind: &str,
        external_id: &str,
        preview: Option<&MediaItem>,
    ) -> Result<DetailReport, ServiceError> {
        let info = self
            .get_extension(addon_id)?
            .ok_or_else(|| ServiceError::ExtensionNotFound(redact_text(addon_id)))?;
        if !info.enabled() {
            return Err(ServiceError::ExtensionDisabled(redact_text(addon_id)));
        }
        let manifest = info.manifest.as_ref().ok_or_else(|| {
            ServiceError::Unsupported(format!(
                "extension `{}` has no stored manifest; reinstall it",
                redact_text(addon_id)
            ))
        })?;
        if !manifest.supports("meta", kind, Some(external_id)) {
            return Err(ServiceError::Unsupported(format!(
                "extension `{}` does not serve meta for {} `{}`",
                redact_text(addon_id),
                redact_text(kind),
                redact_text(external_id)
            )));
        }
        let base_raw = info.record.transport_url.as_deref().ok_or_else(|| {
            ServiceError::Unsupported(format!(
                "extension `{}` has no transport URL",
                redact_text(addon_id)
            ))
        })?;
        let (base, class) = validate_addon_base(base_raw)?;
        let namespace = provider_namespace(&manifest.id);
        // The requested ID is the library key (MediaIdentity alias
        // model): whatever ID the response claims is an alias, never
        // a re-key. A claimed *kind* differing from the requested
        // kind is not an alias but a different item — rejected.
        let requested_id = media_id_for(&namespace, external_id)
            .map_err(|e| ServiceError::InvalidResponse(redact_text(&e.to_string())))?;
        let requested_kind = media_kind_from_addon(kind);
        let now = now_secs();
        // External ID hashed (no plaintext media ID in cache keys),
        // entry scoped to this origin+config-path by base fingerprint.
        let cache_key = format!(
            "meta:v1|{}:{}|{}|{}|{}",
            addon_id.len(),
            addon_id,
            kind,
            sha256_hex(external_id.as_bytes()),
            base_fingerprint(&base)
        );
        // Singleflight: hold this title's gate across cache check,
        // fetch, and cache write, so concurrent details() for the
        // same title coalesce to one request and waiters then hit
        // the fresh cache. Cancellation drops the guard; a failed
        // leader lets the next waiter retry for itself.
        let _flight = self.inflight_gate(&cache_key);
        let _flight_guard = _flight.gate.lock().await;

        // Validate (shape, mapping, kind) *before* caching or
        // serving: one broken meta must not pin an error — or be
        // served stale — after the addon fixes itself.
        let validate = |payload: &serde_json::Value| {
            MetaResponse::deserialize(payload)
                .map_err(|e| {
                    ServiceError::InvalidResponse(format!(
                        "invalid meta response: {}",
                        redact_text(&e.to_string())
                    ))
                })
                .and_then(|response| {
                    let cache_max_age = response.cache.cache_max_age;
                    // Detailed mapping (M-1): playback hints and
                    // extras are preserved, not dropped here.
                    detail_into_detailed_details(&namespace, response.meta)
                        .map_err(|e| ServiceError::InvalidResponse(redact_text(&e.to_string())))
                        .and_then(|detailed| {
                            if let Some(requested_kind) = requested_kind {
                                if detailed.details.item.kind != requested_kind {
                                    return Err(ServiceError::InvalidResponse(format!(
                                        "meta kind mismatch: requested {kind}, \
                                         addon returned {}",
                                        detailed.details.item.kind.as_str()
                                    )));
                                }
                            }
                            Ok((detailed, cache_max_age))
                        })
                })
        };

        let cached = {
            let db = self.lock_db()?;
            db.get_cached_metadata(&cache_key, now)
                .ok()
                .flatten()
                .map(|payload| unwrap_cached_payload(payload, now))
        };
        // Fresh cache serves with no network. A stale-but-valid
        // entry is kept as fallback: refetch first, serve stale
        // only if the refetch fails (a 404 is definitive — the
        // title is gone — and never falls back).
        let mut stale_fallback: Option<(DetailedMediaDetails, i64)> = None;
        let mut resolved: Option<(DetailedMediaDetails, CacheFreshness)> = None;
        if let Some((payload, fresh_until)) = cached {
            if let Ok((valid, _)) = validate(&payload) {
                if fresh_until > now {
                    resolved = Some((valid, CacheFreshness::FreshCache));
                } else {
                    stale_fallback = Some((valid, fresh_until));
                }
            }
            // Invalid cached payload: a miss, refetched below.
        }
        if resolved.is_none() {
            // Explicit details always probe, even a degraded addon
            // (user intent; `crate::health`), and record the
            // outcome. The health kind is captured from the
            // transport error before conversion to `ServiceError`
            // (which would lose e.g. timeout-vs-network), as a
            // closed category only. A definitive 404 proves the
            // addon answered, so it records as a success; client
            // construction failure is local and records nothing.
            let (fetch, fetch_outcome) = async {
                let _permit = self.inner.semaphore.acquire().await;
                let client = match self.inner.client_for_base(&base, class) {
                    Ok(client) => client,
                    Err(e) => return (Err(e), None),
                };
                match fetch_addon_json::<serde_json::Value>(
                    &client,
                    &meta_url(&base, kind, external_id),
                    class,
                )
                .await
                {
                    // Success is recorded only after validation
                    // below; a wrong-shaped payload is a failure.
                    Ok(payload) => (Ok(payload), None),
                    Err(AddonError::HttpStatus(404)) => (
                        Err(ServiceError::NotFound(format!(
                            "{} `{}`",
                            redact_text(kind),
                            redact_text(external_id)
                        ))),
                        Some(HealthOutcome::Success),
                    ),
                    Err(e) => {
                        let outcome = HealthOutcome::Failure(error_kind(&e));
                        (Err(ServiceError::from(e)), Some(outcome))
                    }
                }
            }
            .await;
            match fetch.and_then(|payload| {
                validate(&payload).map(|(valid, cache_max_age)| (payload, valid, cache_max_age))
            }) {
                Ok((payload, valid, cache_max_age)) => {
                    self.record_extension_health(addon_id, HealthOutcome::Success);
                    // Sparse-refetch merge (M-1/D-2): a thin live
                    // response merged over the stale cached copy
                    // cannot strip known hints/extras/episodes.
                    // (The raw payload is cached as served; the
                    // merge is re-derived on every serve.)
                    let valid = match stale_fallback.take() {
                        Some((stale, _)) => merge_richer_detailed_details(&stale, valid),
                        None => valid,
                    };
                    let ttl = effective_ttl(self.inner.config.meta_ttl, cache_max_age);
                    if ttl > 0 {
                        if let Ok(db) = self.lock_db() {
                            let _ = db.put_cached_metadata(
                                &cache_key,
                                &wrap_cached_payload(&payload, expiry(now, ttl)),
                                now,
                                expiry(now, ttl.saturating_add(STALE_SERVE_WINDOW_SECS)),
                            );
                        }
                    }
                    resolved = Some((valid, CacheFreshness::Live));
                }
                Err(e) => {
                    // Transport outcome if there was one, else the
                    // validation failure's category. Recorded even
                    // when stale cache serves: the refetch really
                    // did fail.
                    let outcome = fetch_outcome
                        .or_else(|| service_error_kind(&e).map(HealthOutcome::Failure));
                    if let Some(outcome) = outcome {
                        self.record_extension_health(addon_id, outcome);
                    }
                    match stale_fallback {
                        Some((valid, fresh_until)) if !matches!(e, ServiceError::NotFound(_)) => {
                            tracing::warn!(addon = %redact_text(addon_id),
                                "meta refetch failed; serving stale cache");
                            resolved = Some((valid, CacheFreshness::StaleCache { fresh_until }));
                        }
                        _ => return Err(e),
                    }
                }
            }
        }
        let (detailed, freshness) = resolved.expect("resolved or returned above");
        let from_cache = freshness != CacheFreshness::Live;
        let mut detailed = detailed;
        let identity =
            MediaIdentity::new(requested_id.clone(), Some(detailed.details.item.id.clone()));
        if identity.is_aliased() {
            tracing::debug!(addon = %redact_text(addon_id),
                requested = %redact_text(&requested_id.to_string()),
                claimed = %redact_text(&detailed.details.item.id.to_string()),
                "meta response ID alias; keeping requested key");
        }
        // Canonicalize item + episodes to the requested library key.
        detailed.details.item.id = requested_id.clone();
        for episode in &mut detailed.details.episodes {
            episode.series_id = requested_id.clone();
        }
        // Merge over richer known copies (M-1/D-1): the stored
        // library row first, then the catalog preview that led
        // here — present detail fields win, gaps fill from
        // stored, then preview, so a sparse meta cannot strip a
        // richer poster/description/genres/episodes before
        // display or persistence. Stored rows carry no
        // hints/extras (no DB home yet), so those merge only
        // against the stale-cache copy above.
        let stored = {
            let db = self.lock_db()?;
            match db.get_media_item(&requested_id)? {
                Some(item) => Some(MediaDetails {
                    item,
                    episodes: db.list_episodes(&requested_id)?,
                }),
                None => None,
            }
        };
        if let Some(stored) = stored {
            detailed = merge_richer_detailed_details(
                &DetailedMediaDetails {
                    details: stored,
                    playback: DetailsPlaybackHints::default(),
                    extras: DetailExtras::default(),
                },
                detailed,
            );
        }
        if let Some(preview) = preview {
            detailed = merge_richer_detailed_details(
                &DetailedMediaDetails {
                    details: MediaDetails {
                        item: preview.clone(),
                        episodes: Vec::new(),
                    },
                    playback: DetailsPlaybackHints::default(),
                    extras: DetailExtras::default(),
                },
                detailed,
            );
        }
        let DetailedMediaDetails {
            details,
            playback,
            extras,
        } = detailed;
        let mut season_numbers: Vec<u32> =
            details.episodes.iter().map(|e| e.season_number).collect();
        season_numbers.sort_unstable();
        season_numbers.dedup();
        let seasons: Vec<Season> = season_numbers
            .into_iter()
            .map(|n| Season::new(requested_id.clone(), n))
            .collect();

        self.persist_details(&requested_id, &details, &seasons, now)?;

        Ok(DetailReport {
            result: DetailResult {
                addon_id: addon_id.to_owned(),
                external_id: external_id.to_owned(),
                identity,
                details,
                playback,
                extras,
                seasons,
                from_cache,
            },
            freshness,
        })
    }
}

/// How `install_inner` treats a same-id/different-origin collision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallMode {
    /// Default install: refuse, change nothing.
    RefuseConflict,
    /// Explicit user-confirmed replacement: forget the old identity.
    ReplaceConflict,
}

/// Validate an addon base the user typed (install) or that was stored
/// from such a URL (refresh/catalog/meta), deriving its egress trust
/// class: [`TrustClass::Public`] when the base satisfies the public
/// policy, otherwise [`TrustClass::ConfirmedLocal`]. The base is
/// user-supplied, never addon-supplied, so the local class is scoped
/// to exactly this origin's derived URLs; plaintext-remote,
/// credentialed, and numeric-hostname bases are refused under both
/// classes. (The app layer is responsible for the explicit local
/// grant prompt — `lighthouse_addon::url_requires_local_grant` — before
/// calling install with a local base.)
pub(crate) fn validate_addon_base(raw: &str) -> Result<(Url, TrustClass), ServiceError> {
    // User-typed (or stored-from-user-typed) base: validate under
    // ConfirmedLocal, then derive the class to actually fetch with —
    // a base that satisfies the public policy is fetched as Public
    // even though it was typed by the user. No schema change: the
    // class is re-derived from the stored base on every use.
    let base = validate_base_url_with_class(raw, TrustClass::ConfirmedLocal)
        .map_err(ServiceError::from)?;
    let class = trust_class_for_base(&base);
    Ok((base, class))
}

/// Fetch addon JSON under the base's trust class (egress re-checked
/// on the initial URL and every redirect hop, cross-host JSON
/// redirects refused by the transport).
pub(crate) async fn fetch_addon_json<T: serde::de::DeserializeOwned>(
    client: &AddonClient,
    url: &Url,
    class: TrustClass,
) -> Result<T, AddonError> {
    if let Some(answer) = crate::official::answer(client, url, class).await {
        return serde_json::from_value(answer?)
            .map_err(|error| AddonError::InvalidJson(error.to_string()));
    }
    fetch_json_with_class(client, url, class).await
}

/// Whether a fan-out fetch failure is worth exactly one retry:
/// gateway-class statuses and transient transport faults (connect
/// refused/reset, body cut mid-stream, request send failure) on an
/// idempotent GET. Deliberately excluded: 429 (rate-limiting —
/// backing off means *not* re-asking immediately; the degraded
/// gate + manual Retry own it), 500 and other 4xx/5xx (the addon
/// answered; re-asking the same question instantly rarely changes
/// it and doubles load on a struggling addon), timeouts (the
/// budget is already spent), malformed/oversized payloads (the
/// same bytes would fail again), and policy/egress refusals.
pub(crate) fn retryable_fetch_error(error: &AddonError) -> bool {
    use lighthouse_addon::HttpErrorKind;
    match error {
        AddonError::HttpStatus(502..=504) => true,
        AddonError::Http(http) => matches!(
            http.kind(),
            HttpErrorKind::Connect | HttpErrorKind::Body | HttpErrorKind::Request
        ),
        _ => false,
    }
}

/// Backoff before the single retry: 120–270 ms, jittered
/// deterministically from the URL so a fleet of addons failing in
/// the same instant does not retry in lockstep (no RNG state, no
/// token material — the hash is of the already-redacted-by-policy
/// request target and only its low bits pick a delay).
pub(crate) fn retry_backoff(url: &Url) -> Duration {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in url.as_str().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Duration::from_millis(120 + hash % 151)
}

/// Fan-out fetch with the bounded transient retry above. The
/// retry runs only if the fan-out `deadline` still leaves room
/// for the backoff plus a minimal attempt window; otherwise the
/// original error returns immediately (a retry that cannot finish
/// must not convert a clean 503 into a deadline timeout, and must
/// never extend total fan-out latency past the deadline — the
/// caller's `timeout_at(deadline, …)` also still wraps this).
/// Health records one outcome for the job either way: a retry
/// success is a success (the flap is absorbed, no failure streak),
/// a retry failure records the *second* error's kind.
pub(crate) async fn fetch_addon_json_retrying(
    client: &AddonClient,
    url: &Url,
    class: TrustClass,
    deadline: tokio::time::Instant,
) -> Result<serde_json::Value, AddonError> {
    match fetch_addon_json::<serde_json::Value>(client, url, class).await {
        Ok(payload) => Ok(payload),
        Err(error) if retryable_fetch_error(&error) => {
            let backoff = retry_backoff(url);
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining <= backoff + Duration::from_millis(50) {
                return Err(error);
            }
            tokio::time::sleep(backoff).await;
            fetch_addon_json::<serde_json::Value>(client, url, class).await
        }
        Err(error) => Err(error),
    }
}

/// Origin (`scheme://host[:port]`) — half of an extension's identity.
/// Raw value for identity comparison / client-cache keying only: a
/// token may live in a subdomain label, so display sites must pass
/// origins through `lighthouse_addon::redact_origin` / [`redact_text`]
/// first (S3/S6).
fn origin_of(url: &Url) -> String {
    url.origin().ascii_serialization()
}

/// Origin of an installed record, from its transport (or manifest)
/// URL. `None` for legacy records stored without either URL — their
/// identity cannot be verified, so install treats them as a conflict
/// (explicit replacing is the way through).
fn record_origin(record: &InstalledExtension) -> Option<String> {
    let raw = record
        .transport_url
        .as_deref()
        .or(record.manifest_url.as_deref())?;
    Url::parse(raw).ok().map(|url| origin_of(&url))
}

/// Why a manifest's `behaviorHints` keep it disabled until the user
/// opts in, or `None` if no hint requires that.
fn hint_disabled_reason(manifest: &Manifest) -> Option<String> {
    let hints = &manifest.behavior_hints;
    let mut flags = Vec::new();
    if hints.adult {
        flags.push("adult content");
    }
    if hints.p2p {
        flags.push("peer-to-peer (exposes your IP to peers)");
    }
    if hints.configuration_required {
        flags.push("configuration required before use");
    }
    if flags.is_empty() {
        return None;
    }
    let mut reason = format!(
        "installed disabled — declares {}; enable it explicitly to use it",
        flags.join(", ")
    );
    if hints.configuration_required && hints.configurable {
        reason.push_str(" (it is configurable: configure it first)");
    }
    Some(reason)
}

fn extension_info_with(record: InstalledExtension, manifest: Option<Manifest>) -> ExtensionInfo {
    // Fail closed on identity drift: a manifest whose id is not
    // the record's id must never drive query planning (catalogs
    // would plan under the manifest's namespace while cache,
    // settings, and health key off the record id). Consent paths
    // already check this; the read path now does too, for every
    // caller that builds an `ExtensionInfo`.
    let manifest = match manifest {
        Some(manifest) if manifest.id != record.id => {
            tracing::warn!(
                addon = %redact_text(&record.id),
                "stored manifest id does not match extension record; dropping manifest"
            );
            None
        }
        manifest => manifest,
    };
    let configurable = manifest
        .as_ref()
        .is_some_and(|m| m.behavior_hints.configurable);
    let disabled_reason = if record.enabled {
        None
    } else {
        manifest.as_ref().and_then(hint_disabled_reason)
    };
    ExtensionInfo {
        record,
        manifest,
        disabled_reason,
        configurable,
    }
}

/// Effective scope of one resource name in a manifest: the union,
/// over every entry with that name, of the content types it answers
/// for and the ID prefixes it answers for (`None` = all IDs).
///
/// Normalizing to effective scope is what closes F1: the string form
/// (`"stream"`) inherits the manifest-level `types`/`idPrefixes`,
/// while the object form without `idPrefixes` matches **all** IDs
/// and object-form `types` replace the inherited list. Comparing
/// declared fields instead of effective scope let a refresh widen
/// `movie`/`tt*` to `movie+series`/any-id by switching form.
struct EffectiveScope {
    types: HashSet<String>,
    /// `None` = matches all IDs; `Some(set)` = only IDs starting
    /// with one of the prefixes (empty set matches nothing).
    id_prefixes: Option<HashSet<String>>,
}

fn effective_scopes(manifest: &Manifest) -> HashMap<String, EffectiveScope> {
    let mut scopes: HashMap<String, EffectiveScope> = HashMap::new();
    for resource in &manifest.resources {
        // Effective types: per-resource list if declared, else the
        // manifest-level list (both forms; see `Manifest::supports`).
        let types: &[String] = resource.types().unwrap_or(&manifest.types);
        // Effective prefixes: the two `None`s mean opposite things —
        // string form inherits the manifest list (itself `None` =
        // all IDs), object form without `idPrefixes` is all IDs.
        let prefixes: Option<&[String]> = match resource {
            lighthouse_addon::ResourceRef::Simple(_) => manifest.id_prefixes.as_deref(),
            lighthouse_addon::ResourceRef::Detailed { id_prefixes, .. } => id_prefixes.as_deref(),
        };
        let scope = scopes
            .entry(resource.name().to_owned())
            .or_insert_with(|| EffectiveScope {
                types: HashSet::new(),
                id_prefixes: Some(HashSet::new()),
            });
        scope.types.extend(types.iter().cloned());
        match (&mut scope.id_prefixes, prefixes) {
            // Already all-IDs, or this entry is: union is all IDs.
            (None, _) => {}
            (slot, None) => *slot = None,
            (Some(existing), Some(prefixes)) => {
                existing.extend(prefixes.iter().cloned());
            }
        }
    }
    scopes
}

/// Is every ID matched by `new` also matched by `old`? A new prefix
/// is covered when some old prefix is a prefix of it (`tt` under
/// `t` narrows; `t` under `tt` widens; `""` matches all IDs and is
/// covered only by `""`/all).
fn prefixes_not_widened(old: &Option<HashSet<String>>, new: &Option<HashSet<String>>) -> bool {
    match (old, new) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(old), Some(new)) => new
            .iter()
            .all(|prefix| old.iter().any(|cover| prefix.starts_with(cover.as_str()))),
    }
}

/// Did `adult`/`p2p`/`configurationRequired` turn on in `new`
/// relative to `old`? These are the hints that gate enabled state:
/// newly-on means any prior opt-in does not cover them.
fn hints_newly_on(old: &Manifest, new: &Manifest) -> bool {
    let (old_hints, new_hints) = (&old.behavior_hints, &new.behavior_hints);
    (new_hints.adult && !old_hints.adult)
        || (new_hints.p2p && !old_hints.p2p)
        || (new_hints.configuration_required && !old_hints.configuration_required)
}

/// Length-prefixed field append for canonical fingerprint encoding:
/// field boundaries can never be smuggled by crafted values.
fn push_fingerprint_field(out: &mut String, value: &str) {
    out.push('|');
    out.push_str(&value.len().to_string());
    out.push(':');
    out.push_str(value);
}

/// Sorted, de-duplicated view of a string list (declaration order is
/// not consent).
fn sorted_unique<'a>(values: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let mut values: Vec<&str> = values.into_iter().collect();
    values.sort_unstable();
    values.dedup();
    values
}

fn push_fingerprint_list(out: &mut String, values: &[&str]) {
    push_fingerprint_field(out, &values.len().to_string());
    for value in values {
        push_fingerprint_field(out, value);
    }
}

/// Canonical consent fingerprint (see
/// [`MetadataService::manifest_consent_fingerprint`]). Resources are
/// encoded by effective scope, so the string/object forms of the
/// same scope match; catalog/config/addon-catalog entries are
/// encoded as sorted sub-records. Config `default`/`extra` values
/// are excluded: they are not shown at preview, may carry secrets,
/// and rotating one is not a consent change.
fn manifest_consent_fingerprint(manifest: &Manifest) -> String {
    let mut canonical = String::from("consent-v1");
    push_fingerprint_field(&mut canonical, &manifest.id);
    push_fingerprint_field(&mut canonical, &manifest.name);
    push_fingerprint_field(&mut canonical, &manifest.version);
    push_fingerprint_field(&mut canonical, "types");
    push_fingerprint_list(
        &mut canonical,
        &sorted_unique(manifest.types.iter().map(String::as_str)),
    );
    push_fingerprint_field(&mut canonical, "idPrefixes");
    match &manifest.id_prefixes {
        None => push_fingerprint_field(&mut canonical, "*all*"),
        Some(prefixes) => push_fingerprint_list(
            &mut canonical,
            &sorted_unique(prefixes.iter().map(String::as_str)),
        ),
    }

    push_fingerprint_field(&mut canonical, "resources");
    let scopes = effective_scopes(manifest);
    let names = sorted_unique(scopes.keys().map(String::as_str));
    push_fingerprint_field(&mut canonical, &names.len().to_string());
    for name in names {
        let scope = &scopes[name];
        push_fingerprint_field(&mut canonical, name);
        push_fingerprint_list(
            &mut canonical,
            &sorted_unique(scope.types.iter().map(String::as_str)),
        );
        match &scope.id_prefixes {
            None => push_fingerprint_field(&mut canonical, "*all*"),
            Some(prefixes) => push_fingerprint_list(
                &mut canonical,
                &sorted_unique(prefixes.iter().map(String::as_str)),
            ),
        }
    }

    push_fingerprint_field(&mut canonical, "catalogs");
    let mut catalogs: Vec<String> = manifest
        .catalogs
        .iter()
        .map(|catalog| {
            let mut entry = String::new();
            push_fingerprint_field(&mut entry, &catalog.kind);
            push_fingerprint_field(&mut entry, &catalog.id);
            push_fingerprint_field(&mut entry, &catalog.name);
            let mut extras: Vec<String> = catalog
                .extra
                .iter()
                .map(|extra| {
                    let mut sub = String::new();
                    push_fingerprint_field(&mut sub, &extra.name);
                    push_fingerprint_field(&mut sub, if extra.is_required { "1" } else { "0" });
                    match &extra.options {
                        None => push_fingerprint_field(&mut sub, "*none*"),
                        Some(options) => push_fingerprint_list(
                            &mut sub,
                            &sorted_unique(options.iter().map(String::as_str)),
                        ),
                    }
                    push_fingerprint_field(
                        &mut sub,
                        &extra
                            .options_limit
                            .map_or_else(|| "*none*".to_owned(), |limit| limit.to_string()),
                    );
                    sub
                })
                .collect();
            extras.sort_unstable();
            push_fingerprint_field(&mut entry, &extras.len().to_string());
            for extra in &extras {
                push_fingerprint_field(&mut entry, extra);
            }
            entry
        })
        .collect();
    catalogs.sort_unstable();
    push_fingerprint_field(&mut canonical, &catalogs.len().to_string());
    for catalog in &catalogs {
        push_fingerprint_field(&mut canonical, catalog);
    }

    push_fingerprint_field(&mut canonical, "behaviorHints");
    let hints = &manifest.behavior_hints;
    for (label, on) in [
        ("configurable", hints.configurable),
        ("configurationRequired", hints.configuration_required),
        ("adult", hints.adult),
        ("p2p", hints.p2p),
        ("epgProvider", hints.epg_provider),
    ] {
        push_fingerprint_field(&mut canonical, label);
        push_fingerprint_field(&mut canonical, if on { "1" } else { "0" });
    }

    push_fingerprint_field(&mut canonical, "config");
    let mut config: Vec<String> = manifest
        .config
        .iter()
        .map(|field| {
            let mut entry = String::new();
            push_fingerprint_field(&mut entry, &field.key);
            push_fingerprint_field(&mut entry, &field.kind);
            push_fingerprint_field(&mut entry, field.title.as_deref().unwrap_or(""));
            push_fingerprint_field(
                &mut entry,
                match field.required {
                    None => "*unset*",
                    Some(true) => "1",
                    Some(false) => "0",
                },
            );
            push_fingerprint_field(
                &mut entry,
                &field.options.as_ref().map_or_else(
                    || "*none*".to_owned(),
                    |options| serde_json::Value::Array(options.clone()).to_string(),
                ),
            );
            entry
        })
        .collect();
    config.sort_unstable();
    push_fingerprint_field(&mut canonical, &config.len().to_string());
    for field in &config {
        push_fingerprint_field(&mut canonical, field);
    }

    push_fingerprint_field(&mut canonical, "addonCatalogs");
    let mut addon_catalogs: Vec<String> = manifest
        .addon_catalogs
        .iter()
        .map(|catalog| {
            let mut entry = String::new();
            push_fingerprint_field(&mut entry, &catalog.kind);
            push_fingerprint_field(&mut entry, &catalog.id);
            push_fingerprint_field(&mut entry, catalog.name.as_deref().unwrap_or(""));
            entry
        })
        .collect();
    addon_catalogs.sort_unstable();
    push_fingerprint_field(&mut canonical, &addon_catalogs.len().to_string());
    for catalog in &addon_catalogs {
        push_fingerprint_field(&mut canonical, catalog);
    }

    sha256_hex(canonical.as_bytes())
}

/// Escalations of a fetched update over the installed record:
/// identity/origin drift plus [`consent_escalations`] against the
/// stored manifest. Shared by refresh (refuses on any) and update
/// preview (lists them for consent), so the two can never disagree
/// about what needs reconsent.
fn update_escalations(
    id: &str,
    current: &ExtensionInfo,
    base: &Url,
    manifest: &Manifest,
) -> Vec<String> {
    let mut changes = Vec::new();
    if manifest.id != id {
        changes.push(format!(
            "manifest id changed from `{}` to `{}`",
            redact_text(id),
            redact_text(&manifest.id)
        ));
    }
    if record_origin(&current.record).as_deref() != Some(origin_of(base).as_str()) {
        changes.push(format!(
            "origin changed from {} to {}",
            record_origin(&current.record)
                .map(|origin| redact_text(&origin))
                .unwrap_or_else(|| "<unknown>".to_owned()),
            lighthouse_addon::redact_origin(base)
        ));
    }
    match &current.manifest {
        Some(stored) if stored.id == id => {
            changes.extend(consent_escalations(stored, manifest));
        }
        // CS-2: no readable stored manifest (corrupt, legacy
        // record without one, or one stored under a different
        // id) means the consent on file cannot be verified.
        // Fail closed — treat the update as needing full
        // reconsent instead of accepting any escalation,
        // enabled, including the adult/p2p hint gate.
        _ => changes.push(
            "stored manifest is missing or unreadable, so existing \
             consent cannot be verified; preview the update to reconsent"
                .to_owned(),
        ),
    }
    changes
}

/// Escalations in `new` beyond what `old` declared — the changes a
/// refresh (or unbound reinstall) must not accept silently. Empty
/// means the update stays within the consent given at install.
/// Scope (EXT-4): effective resource scope (names/types/ID
/// prefixes), every `behaviorHints` flag turning on, a name
/// change, added/changed catalogs (kind/id/name, extras — notably
/// a new `search` extra, which routes future user search text to
/// a previously browse-only catalog), added/changed config fields
/// (key/kind/title/required/options; `default` values are secrets,
/// not consent, and are ignored), and added/changed addon
/// catalogs. Removals/narrowing and version/description changes
/// stay within consent.
fn consent_escalations(old: &Manifest, new: &Manifest) -> Vec<String> {
    let mut changes = Vec::new();
    if old.name != new.name {
        changes.push(format!(
            "name changed from `{}` to `{}`",
            redact_text(&old.name),
            redact_text(&new.name)
        ));
    }
    let old_scopes = effective_scopes(old);
    let new_scopes = effective_scopes(new);
    // Deterministic report order: manifest declaration order.
    let mut reported: HashSet<&str> = HashSet::new();
    for resource in &new.resources {
        let name = resource.name();
        if !reported.insert(name) {
            continue;
        }
        let Some(previous) = old_scopes.get(name) else {
            changes.push(format!("added resource `{}`", redact_text(name)));
            continue;
        };
        let current = &new_scopes[name];
        if current.types.iter().any(|t| !previous.types.contains(t)) {
            changes.push(format!(
                "resource `{}` widened its content types",
                redact_text(name)
            ));
        }
        if !prefixes_not_widened(&previous.id_prefixes, &current.id_prefixes) {
            changes.push(format!(
                "resource `{}` widened its ID prefixes",
                redact_text(name)
            ));
        }
    }
    let (old_hints, new_hints) = (&old.behavior_hints, &new.behavior_hints);
    for (flag, was, is) in [
        (
            "configurable",
            old_hints.configurable,
            new_hints.configurable,
        ),
        (
            "configurationRequired",
            old_hints.configuration_required,
            new_hints.configuration_required,
        ),
        ("adult", old_hints.adult, new_hints.adult),
        ("p2p", old_hints.p2p, new_hints.p2p),
        (
            "epgProvider",
            old_hints.epg_provider,
            new_hints.epg_provider,
        ),
    ] {
        if is && !was {
            changes.push(format!("behaviorHints.{flag} turned on"));
        }
    }
    // Catalogs, keyed by (type, id); duplicate entries union, so a
    // second entry cannot smuggle an extra past the first.
    for catalog in &new.catalogs {
        let label = format!(
            "`{}/{}`",
            redact_text(&catalog.kind),
            redact_text(&catalog.id)
        );
        let previous: Vec<&CatalogDef> = old
            .catalogs
            .iter()
            .filter(|c| c.kind == catalog.kind && c.id == catalog.id)
            .collect();
        if previous.is_empty() {
            changes.push(format!("added catalog {label}"));
            continue;
        }
        if !previous.iter().any(|c| c.name == catalog.name) {
            changes.push(format!("catalog {label} changed its name"));
        }
        for extra in &catalog.extra {
            let old_extras: Vec<&CatalogExtraDef> = previous
                .iter()
                .flat_map(|c| c.extra.iter())
                .filter(|e| e.name == extra.name)
                .collect();
            if old_extras.is_empty() {
                changes.push(format!(
                    "catalog {label} added `{}` extra",
                    redact_text(&extra.name)
                ));
                continue;
            }
            // Widened/changed extra: requiredness flipped (a
            // search-required catalog becoming browse-queryable, or
            // vice versa), options widened past the consented set
            // (declared options dropped = unrestricted), or the
            // options limit raised/removed.
            let widened = old_extras.iter().all(|old_extra| {
                old_extra.is_required != extra.is_required
                    || match (&old_extra.options, &extra.options) {
                        (Some(old_options), Some(new_options)) => {
                            new_options.iter().any(|o| !old_options.contains(o))
                        }
                        (Some(_), None) => true,
                        _ => false,
                    }
                    || match (old_extra.options_limit, extra.options_limit) {
                        (Some(old_limit), Some(new_limit)) => new_limit > old_limit,
                        (Some(_), None) => true,
                        _ => false,
                    }
            });
            if widened {
                changes.push(format!(
                    "catalog {label} changed `{}` extra",
                    redact_text(&extra.name)
                ));
            }
        }
    }
    // Config fields, keyed by `key` (duplicates union likewise).
    for field in &new.config {
        let previous: Vec<_> = old.config.iter().filter(|f| f.key == field.key).collect();
        if previous.is_empty() {
            changes.push(format!("added config field `{}`", redact_text(&field.key)));
        } else if !previous.iter().any(|f| {
            f.kind == field.kind
                && f.title == field.title
                && f.required == field.required
                && f.options == field.options
        }) {
            changes.push(format!(
                "config field `{}` changed",
                redact_text(&field.key)
            ));
        }
    }
    // Addon catalogs, keyed by (type, id).
    for catalog in &new.addon_catalogs {
        let label = format!(
            "`{}/{}`",
            redact_text(&catalog.kind),
            redact_text(&catalog.id)
        );
        let previous: Vec<_> = old
            .addon_catalogs
            .iter()
            .filter(|c| c.kind == catalog.kind && c.id == catalog.id)
            .collect();
        if previous.is_empty() {
            changes.push(format!("added addon catalog {label}"));
        } else if !previous.iter().any(|c| c.name == catalog.name) {
            changes.push(format!("addon catalog {label} changed its name"));
        }
    }
    // Duplicate declarations report once, order preserved.
    let mut seen: HashSet<String> = HashSet::new();
    changes.retain(|change| seen.insert(change.clone()));
    changes
}

/// Redact every URL (and any bare token-like word) inside free text.
/// Delegates to [`lighthouse_addon::redact_text`]; applied at every
/// error/log boundary in this crate as defense in depth.
pub(crate) fn redact_text(text: &str) -> String {
    lighthouse_addon::redact_text(text)
}

/// Logo/background gate beyond [`Manifest::validate_with_class`]:
/// artwork is addon-supplied, so it must pass the *public* egress
/// policy unless it is same-origin with a confirmed-local base.
/// `validate_with_class(ConfirmedLocal)` alone would accept artwork
/// on any LAN host; the grant covers only the origin the user typed
/// (same rule as stream/subtitle gating, `class_for_addon_supplied_url`).
fn validate_manifest_artwork(
    manifest: &Manifest,
    base: &Url,
    class: TrustClass,
) -> Result<(), ServiceError> {
    let confirmed_local_base = (class == TrustClass::ConfirmedLocal).then_some(base);
    for (field, url) in [
        ("logo", &manifest.logo),
        ("background", &manifest.background),
    ] {
        if let Some(url) = url {
            // This picture is never loaded, so an old plain-http address on a
            // public host is no reason to refuse the provider. Private and
            // malformed addresses still are.
            let secure = url
                .strip_prefix("http://")
                .map(|rest| format!("https://{rest}"));
            if secure.is_some_and(|url| validate_addon_supplied_url(&url, None).is_ok()) {
                continue;
            }
            validate_addon_supplied_url(url, confirmed_local_base).map_err(|_| {
                ServiceError::InvalidManifest(format!(
                    "manifest field `{field}` is not an allowed artwork URL: {}",
                    redact_text(url)
                ))
            })?;
        }
    }
    Ok(())
}

fn extension_info(record: InstalledExtension) -> ExtensionInfo {
    // Re-validate the stored manifest under the trust class derived
    // from its stored base — the same derivation install/fetch use.
    // Validating a confirmed-local addon's manifest as Public drops
    // it whenever its logo/background is same-origin local artwork
    // (install succeeded, then every query refused the addon).
    // Conversely a public base still gets public validation, so a
    // public addon cannot smuggle local artwork past re-read; and
    // the artwork check keeps a local grant scoped to its origin.
    // Records with no usable stored URL fall back to public
    // validation only (never a local grant without a base).
    let stored_base = record
        .transport_url
        .as_deref()
        .or(record.manifest_url.as_deref())
        .and_then(|raw| validate_addon_base(raw).ok());
    let manifest = record.manifest_json.as_deref().and_then(|json| {
        let parsed: Result<Manifest, _> = serde_json::from_str(json);
        match parsed {
            Ok(manifest) => {
                // Identity check first (see `extension_info_with`):
                // a stored manifest claiming another id is dropped,
                // however well-formed, so planning can never run
                // under a namespace the record does not own.
                let valid = manifest.id == record.id
                    && match &stored_base {
                        Some((base, class)) => {
                            manifest.validate_with_class(*class).is_ok()
                                && validate_manifest_artwork(&manifest, base, *class).is_ok()
                        }
                        None => manifest.validate().is_ok(),
                    };
                if valid {
                    Some(manifest)
                } else {
                    tracing::warn!(addon = %redact_text(&record.id), "stored manifest fails validation");
                    None
                }
            }
            Err(e) => {
                tracing::warn!(addon = %redact_text(&record.id), error = %redact_text(&e.to_string()),
                    "stored manifest unparsable");
                None
            }
        }
    });
    extension_info_with(record, manifest)
}

/// CS-4: admit one planned row (catalog job or per-extension error
/// row) against the `max_catalog_jobs` cap. Returns `true` when the
/// row may be retained; otherwise counts it as over-cap and keeps
/// the first such row as the summary row's identity.
fn admit_planned_row(
    planned_jobs: &mut usize,
    over_cap: &mut usize,
    first_over_cap: &mut Option<CatalogRow>,
    cap: usize,
    over_cap_row: impl FnOnce() -> CatalogRow,
) -> bool {
    if *planned_jobs >= cap {
        *over_cap += 1;
        if first_over_cap.is_none() {
            *first_over_cap = Some(over_cap_row());
        }
        false
    } else {
        *planned_jobs += 1;
        true
    }
}

/// A stale catalog row kept as fallback, with its `fresh_until`.
type StaleFallback = Option<(CatalogRow, i64)>;

/// One cache-miss catalog job awaiting fan-out: row index, job,
/// and its stale fallback, if any.
type CatalogMiss = (usize, CatalogJob, StaleFallback);

/// Spawn rank per planned catalog miss, from `(addon_id,
/// is_recovery_probe)` in plan order. Lower spawns first (and
/// takes a concurrency permit first). Healthy jobs rank before
/// recovery probes; within each class, jobs interleave
/// round-robin across addons by per-addon occurrence, so no
/// single slow addon can occupy every permit while other
/// addons' first catalogs wait past the fan-out deadline.
/// Ranks are unique and preserve plan order within an addon.
fn fair_spawn_ranks(jobs: &[(&str, bool)]) -> Vec<usize> {
    let mut occurrence: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut keyed: Vec<(bool, usize, usize)> = Vec::with_capacity(jobs.len());
    for (plan_index, (addon_id, is_probe)) in jobs.iter().enumerate() {
        let nth = occurrence.entry(addon_id).or_insert(0);
        keyed.push((*is_probe, *nth, plan_index));
        *nth += 1;
    }
    let mut order: Vec<usize> = (0..jobs.len()).collect();
    order.sort_by_key(|&i| keyed[i]);
    let mut ranks = vec![0usize; jobs.len()];
    for (rank, plan_index) in order.into_iter().enumerate() {
        ranks[plan_index] = rank;
    }
    ranks
}

/// Admit one cache-miss catalog job to the network fan-out under
/// the degraded-health gate (`crate::health`): healthy addons
/// always, a degraded addon only as its single recovery probe for
/// this call, otherwise not at all — the row then serves its stale
/// copy when one exists, else a named skipped error row (never a
/// silently dropped row, and a skip records no new failure).
#[allow(clippy::too_many_arguments)]
fn admit_catalog_miss(
    index: usize,
    job: CatalogJob,
    stale: StaleFallback,
    health_gate: &HealthGate,
    now: i64,
    probed: &mut HashSet<String>,
    rows: &mut [Option<(CatalogRow, CacheFreshness)>],
    misses: &mut Vec<CatalogMiss>,
) {
    let admitted = match health_gate.decision(&job.addon_id, now) {
        GateDecision::Normal => true,
        GateDecision::Probe => probed.insert(job.addon_id.clone()),
        GateDecision::Skip => false,
    };
    if admitted {
        misses.push((index, job, stale));
    } else {
        rows[index] = Some(match stale {
            Some((row, fresh_until)) => (row, CacheFreshness::StaleCache { fresh_until }),
            None => (
                job_error_row(&job, DEGRADED_SKIP_MESSAGE.into()),
                CacheFreshness::NotServed,
            ),
        });
    }
}

fn error_row(
    info: &ExtensionInfo,
    catalog_kind: &str,
    catalog_id: &str,
    catalog_name: &str,
    message: String,
) -> CatalogRow {
    CatalogRow {
        addon_id: info.record.id.clone(),
        addon_name: info.record.name.clone(),
        catalog_kind: catalog_kind.to_owned(),
        catalog_id: catalog_id.to_owned(),
        catalog_name: catalog_name.to_owned(),
        entries: Vec::new(),
        error: Some(message),
        from_cache: false,
        skip: 0,
        next_skip: None,
        extra: Vec::new(),
    }
}

/// One planned catalog fetch.
struct CatalogJob {
    addon_id: String,
    addon_name: String,
    namespace: String,
    catalog: CatalogDef,
    url: Url,
    cache_key: String,
    skip: u32,
    supports_skip: bool,
    /// Requested content kind, applied to mapped entries (a
    /// catalog of unmapped kind like `anime` may carry both movie
    /// and series items; a movie catalog may carry series items).
    kind_filter: Option<MediaKind>,
    /// Egress trust class of the addon's base (public vs
    /// confirmed-local), selecting fetch policy.
    class: TrustClass,
    /// Per-addon egress client for that base/class.
    client: AddonClient,
}

/// First extra declared under `name`, case-insensitively. Extra
/// names are protocol tokens (`search`/`genre`/`skip`), but real
/// manifests vary the case and `declared_genres` already matched
/// case-insensitively — planning must agree with it.
fn declared_extra<'a>(catalog: &'a CatalogDef, name: &str) -> Option<&'a CatalogExtraDef> {
    catalog
        .extra
        .iter()
        .find(|e| e.name.eq_ignore_ascii_case(name))
}

/// Genre comparison key: whitespace collapsed, Unicode-lowercased
/// (mirrors `discovery::genre_key`, so `Sci  Fi`/`sci fi` agree).
fn genre_value_key(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Resolve a requested genre against a catalog's declared `genre`
/// extras: `Some((declared extra name, value to send))`, or `None`
/// to skip the catalog. When any `genre` extra declares (non-empty)
/// options, the request must match one of them case/whitespace-
/// insensitively and the declared spelling is sent; no match means
/// this catalog cannot serve that filter (see planning comment).
/// With no declared options the value passes through as-is.
fn canonical_genre<'a>(catalog: &'a CatalogDef, requested: &'a str) -> Option<(&'a str, &'a str)> {
    let mut first: Option<&CatalogExtraDef> = None;
    let mut declared_options = false;
    let requested_key = genre_value_key(requested);
    for extra in catalog
        .extra
        .iter()
        .filter(|e| e.name.eq_ignore_ascii_case("genre"))
    {
        first.get_or_insert(extra);
        if let Some(options) = &extra.options {
            for option in options.iter().filter(|o| !o.trim().is_empty()) {
                declared_options = true;
                if genre_value_key(option) == requested_key {
                    return Some((extra.name.as_str(), option.as_str()));
                }
            }
        }
    }
    if declared_options {
        None
    } else {
        first.map(|extra| (extra.name.as_str(), requested))
    }
}

/// Map a catalog response to a row. Also returns how many previews
/// mapped to a valid item before kind filtering/dedup, so callers
/// can tell "all unmappable" (broken addon) apart from "all
/// filtered out by the requested kind" (honest empty row).
fn map_catalog_row(
    job: &CatalogJob,
    response: CatalogResponse,
    from_cache: bool,
) -> (CatalogRow, usize) {
    let raw_count = response.metas.len();
    let mut mapped = 0usize;
    let mut entries = Vec::with_capacity(raw_count);
    // Dedup within the row by media ID (first wins), matching search:
    // a response repeating one preview must not become a row of
    // identical tiles. Raw count still drives pagination offset.
    let mut seen: HashSet<MediaId> = HashSet::new();
    for preview in response.metas {
        let external_id = preview.id.clone();
        let addon_kind = preview.kind.clone();
        match preview_into_item(&job.namespace, preview) {
            Ok(item) => {
                mapped += 1;
                if job.kind_filter.is_some_and(|kind| item.kind != kind) {
                    continue;
                }
                if seen.insert(item.id.clone()) {
                    entries.push(CatalogEntry {
                        addon_id: job.addon_id.clone(),
                        addon_name: job.addon_name.clone(),
                        catalog_kind: job.catalog.kind.clone(),
                        catalog_id: job.catalog.id.clone(),
                        addon_kind,
                        external_id,
                        item,
                    });
                }
            }
            Err(e) => {
                tracing::debug!(addon = %redact_text(&job.addon_id), error = %redact_text(&e.to_string()),
                    "skipping unmappable catalog item");
            }
        }
    }
    let next_skip = if job.supports_skip && raw_count > 0 {
        job.skip
            .checked_add(u32::try_from(raw_count).unwrap_or(u32::MAX))
    } else {
        None
    };
    let row = CatalogRow {
        addon_id: job.addon_id.clone(),
        addon_name: job.addon_name.clone(),
        catalog_kind: job.catalog.kind.clone(),
        catalog_id: job.catalog.id.clone(),
        catalog_name: job.catalog.display_name().to_owned(),
        entries,
        error: None,
        from_cache,
        skip: job.skip,
        next_skip,
        extra: job.catalog.extra.clone(),
    };
    (row, mapped)
}

fn job_error_row(job: &CatalogJob, message: String) -> CatalogRow {
    CatalogRow {
        addon_id: job.addon_id.clone(),
        addon_name: job.addon_name.clone(),
        catalog_kind: job.catalog.kind.clone(),
        catalog_id: job.catalog.id.clone(),
        catalog_name: job.catalog.display_name().to_owned(),
        entries: Vec::new(),
        error: Some(message),
        from_cache: false,
        skip: job.skip,
        next_skip: None,
        extra: job.catalog.extra.clone(),
    }
}

fn clean(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

/// Our TTL, shortened by the addon's `cacheMaxAge` when present.
/// Capped at [`MAX_SERVICE_TTL`] regardless of source, so a hostile
/// `cacheMaxAge` cannot pin a response (or overflow expiry math).
pub(crate) fn effective_ttl(ours: Duration, cache_max_age: Option<u64>) -> i64 {
    let ours = ours.min(MAX_SERVICE_TTL).as_secs();
    let ttl = cache_max_age.map_or(ours, |theirs| ours.min(theirs));
    i64::try_from(ttl.min(MAX_SERVICE_TTL.as_secs())).unwrap_or(i64::MAX)
}

/// Cache expiry instant: saturating, never overflowing/wrapping.
pub(crate) fn expiry(now: i64, ttl: i64) -> i64 {
    now.saturating_add(ttl.max(0))
}

/// Stale-serving cache envelope. `lighthouse-db`'s cache API deletes
/// expired rows on read and the startup purge deletes them too, so
/// freshness cannot live in the row's `expires_at` alone: the row
/// is stored with a hard expiry of `fresh_until +
/// STALE_SERVE_WINDOW_SECS`, and the freshness deadline travels
/// inside this envelope. Only catalog/meta payloads are wrapped
/// (never stream/subtitle URLs). Legacy unwrapped rows are treated
/// as fresh until their DB expiry deletes them — they simply get
/// no stale window until rewritten.
const CACHE_ENVELOPE_KEY: &str = "__chez_cache_v1";

pub(crate) fn wrap_cached_payload(
    payload: &serde_json::Value,
    fresh_until: i64,
) -> serde_json::Value {
    serde_json::json!({
        CACHE_ENVELOPE_KEY: {
            "fresh_until": fresh_until,
            "payload": payload,
        }
    })
}

/// Inverse of [`wrap_cached_payload`]: `(payload, fresh_until)`.
/// An unwrapped (legacy) payload reports `fresh_until = i64::MAX`
/// in the sense "fresh for as long as the DB row survives"; the
/// DB hard expiry is what bounds it. `now` is accepted for call-site
/// clarity/future policy and currently unused.
pub(crate) fn unwrap_cached_payload(
    payload: serde_json::Value,
    _now: i64,
) -> (serde_json::Value, i64) {
    if let serde_json::Value::Object(mut map) = payload {
        if map.len() == 1 {
            if let Some(serde_json::Value::Object(mut envelope)) = map.remove(CACHE_ENVELOPE_KEY) {
                if let (Some(fresh_until), Some(inner)) = (
                    envelope
                        .get("fresh_until")
                        .and_then(serde_json::Value::as_i64),
                    envelope.remove("payload"),
                ) {
                    return (inner, fresh_until);
                }
            }
        }
        return (serde_json::Value::Object(map), i64::MAX);
    }
    (payload, i64::MAX)
}

/// Identity of one addon *configuration*: SHA-256 of origin + base
/// path. The path is where config tokens live, so it enters cache
/// keys only as this hash — never raw, never logged. Reinstalling
/// the same addon id under a different config path (account switch)
/// or origin therefore misses the previous configuration's cache
/// instead of serving its catalog/meta/stream data.
pub(crate) fn base_fingerprint(base: &Url) -> String {
    sha256_hex(format!("{}\0{}", origin_of(base), base.path()).as_bytes())
}

fn catalog_cache_key(
    addon_id: &str,
    base: &Url,
    catalog: &CatalogDef,
    search: Option<&str>,
    genre: Option<&str>,
    skip: u32,
) -> String {
    // The addon id stays length-prefixed and readable so uninstall can
    // purge exactly this addon's rows; user text (search, genre) is
    // SHA-256 hex only — plaintext queries must never persist in
    // `cached_metadata` keys (v1 embedded them; uninstall purges both
    // key versions). Distinct presence flags keep "no search" apart
    // from an empty-string search. The trailing base fingerprint
    // scopes the entry to one origin+config-path (hashed; see
    // `base_fingerprint`) without changing the purgeable prefix.
    let search = search.map_or_else(|| "-".to_owned(), |q| sha256_hex(q.as_bytes()));
    let genre = genre.map_or_else(|| "-".to_owned(), |g| sha256_hex(g.as_bytes()));
    format!(
        "catalog:v2|{}:{}|{}:{}|{}:{}|{}|{}|{}|{}",
        addon_id.len(),
        addon_id,
        catalog.kind.len(),
        catalog.kind,
        catalog.id.len(),
        catalog.id,
        search,
        genre,
        skip,
        base_fingerprint(base)
    )
}

pub(crate) fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Every word of the search begins a word of the title.
fn title_has_words(title: &str, query: &str) -> bool {
    let words = |text: &str| -> Vec<String> {
        text.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let (title, query) = (words(title), words(query));
    !query.is_empty()
        && query
            .iter()
            .all(|word| title.iter().any(|part| part.starts_with(word.as_str())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{manifest_a, FixtureResponse, FixtureServer};
    use std::time::Instant;

    fn service() -> MetadataService {
        MetadataService::new(Database::open_in_memory().unwrap()).unwrap()
    }

    #[test]
    fn s4_s6_service_error_and_extension_info_debug_display_redact_secrets() {
        const TOKEN: &str = "SECRETTOKEN1234567890";
        let url = format!("https://{TOKEN}.addons.example.org/{TOKEN}/manifest.json");
        let errors = [
            ServiceError::InvalidUrl(url.clone()),
            ServiceError::InvalidManifest(url.clone()),
            ServiceError::Network(url.clone()),
            ServiceError::InvalidResponse(url.clone()),
            ServiceError::NotFound(url.clone()),
            ServiceError::ExtensionNotFound(url.clone()),
            ServiceError::ExtensionDisabled(url.clone()),
            ServiceError::Unsupported(url.clone()),
            ServiceError::Internal(url.clone()),
            ServiceError::IdentityConflict {
                id: format!("org.example.{TOKEN}"),
                existing_origin: format!("https://{TOKEN}.addons.example.org"),
                new_origin: format!("https://{TOKEN}.other.example.org"),
            },
            ServiceError::ReconsentRequired {
                changes: vec![format!("origin changed to {url}")],
            },
            ServiceError::Database(DbError::InvalidData(url.clone())),
        ];
        for err in &errors {
            for rendered in [format!("{err}"), format!("{err:?}")] {
                assert!(
                    !rendered
                        .to_ascii_lowercase()
                        .contains(&TOKEN.to_ascii_lowercase()),
                    "ServiceError leaked secret: {rendered}"
                );
            }
        }
        // Benign diagnostics survive redaction.
        assert_eq!(
            ServiceError::ExtensionNotFound("org.example.addon".into()).to_string(),
            "extension not installed: org.example.addon"
        );
        let info = ExtensionInfo {
            record: InstalledExtension {
                id: format!("org.example.{TOKEN}"),
                name: format!("Addon {TOKEN}"),
                version: TOKEN.to_owned(),
                manifest_url: Some(url.clone()),
                transport_url: Some(url.clone()),
                manifest_json: Some(format!("{{\"token\":\"{TOKEN}\"}}")),
                enabled: true,
                installed_at: 1,
                updated_at: 2,
            },
            manifest: None,
            disabled_reason: Some(format!("disabled {TOKEN}")),
            configurable: false,
        };
        let debug = format!("{info:?}");
        assert!(
            !debug
                .to_ascii_lowercase()
                .contains(&TOKEN.to_ascii_lowercase()),
            "ExtensionInfo Debug leaked secret: {debug}"
        );
    }

    async fn install_a_and_broken(server: &FixtureServer, svc: &MetadataService) {
        svc.install_extension(&server.url("/a/manifest.json"))
            .await
            .unwrap();
        svc.install_extension(&server.url("/broken")).await.unwrap();
    }

    #[tokio::test]
    async fn install_list_enable_disable_uninstall() {
        let server = FixtureServer::start().await;
        let svc = service();

        // Full manifest URL and bare base URL (with trailing slash) both work.
        let a = svc
            .install_extension(&server.url("/a/manifest.json"))
            .await
            .unwrap();
        assert_eq!(a.id(), "org.example.dev-fixture-a");
        assert!(a.enabled());
        assert_eq!(a.manifest.as_ref().unwrap().catalogs.len(), 4);
        assert!(a.record.manifest_json.is_some(), "raw manifest persisted");
        assert_eq!(
            a.record.transport_url.as_deref(),
            Some(server.url("/a").as_str())
        );
        let b = svc
            .install_extension(&format!("{}/", server.url("/b")))
            .await
            .unwrap();
        assert_eq!(b.id(), "org.example.dev-fixture-b");

        let listed = svc.list_extensions().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|e| e.manifest.is_some()));

        // Disable A: catalogs come only from B (search-only, so a browse
        // yields no rows at all rather than A's rows).
        assert!(svc.set_extension_enabled(a.id(), false).unwrap());
        assert!(!svc.get_extension(a.id()).unwrap().unwrap().enabled());
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert!(page.rows.is_empty(), "disabled + search-only = no rows");
        assert!(svc.set_extension_enabled(a.id(), true).unwrap());
        assert!(!svc.set_extension_enabled("missing", true).unwrap());

        // Uninstall B; second uninstall reports false.
        assert!(svc.uninstall_extension(b.id()).unwrap());
        assert!(!svc.uninstall_extension(b.id()).unwrap());
        assert_eq!(svc.list_extensions().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn install_rejects_invalid_url_and_manifest() {
        let server = FixtureServer::start().await;
        let svc = service();

        // Plaintext remote http is rejected before any fetch.
        let err = svc
            .install_extension("http://addons.example.org/manifest.json")
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::InvalidUrl(_)), "{err:?}");
        let err = svc
            .install_extension("ftp://example.org/x")
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::InvalidUrl(_)));
        let err = svc.install_extension("not a url").await.unwrap_err();
        assert!(matches!(err, ServiceError::InvalidUrl(_)));

        // Manifest failing validation (empty id) and non-JSON manifest.
        let err = svc
            .install_extension(&server.url("/badmanifest/manifest.json"))
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::InvalidManifest(_)), "{err:?}");
        let err = svc
            .install_extension(&server.url("/notjson"))
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::InvalidManifest(_)), "{err:?}");

        // Missing manifest: typed HTTP status.
        let err = svc
            .install_extension(&server.url("/nope"))
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::HttpStatus(404)), "{err:?}");

        assert!(
            svc.list_extensions().unwrap().is_empty(),
            "nothing persisted"
        );
    }

    #[tokio::test]
    async fn reinstall_updates_version_preserving_enabled() {
        let server = FixtureServer::start().await;
        let svc = service();
        let a = svc.install_extension(&server.url("/a")).await.unwrap();
        svc.set_extension_enabled(a.id(), false).unwrap();

        // Fixture addon "publishes" v2; reinstall via refresh.
        server.set_route(
            "/a/manifest.json",
            FixtureResponse::json(manifest_a("2.0.0")),
        );
        let refreshed = svc.refresh_extension(a.id()).await.unwrap();
        assert_eq!(refreshed.version(), "2.0.0");
        assert!(!refreshed.enabled(), "enabled state preserved");
        assert_eq!(refreshed.record.installed_at, a.record.installed_at);
        assert_eq!(svc.list_extensions().unwrap().len(), 1);

        let err = svc.refresh_extension("missing").await.unwrap_err();
        assert!(matches!(err, ServiceError::ExtensionNotFound(_)));
    }

    #[tokio::test]
    async fn catalog_fetch_mapping_cache_and_degradation() {
        let server = FixtureServer::start().await;
        let svc = service();
        install_a_and_broken(&server, &svc).await;

        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        // A movie top + A series top + broken error row; search-required
        // catalogs are skipped while browsing.
        assert_eq!(page.rows.len(), 3);
        let movie_row = &page.rows[0];
        assert_eq!(movie_row.catalog_id, "top");
        assert!(!movie_row.from_cache);
        // Two valid items; the empty-name and unknown-type previews are
        // skipped, not fatal.
        assert_eq!(movie_row.entries.len(), 2);
        assert_eq!(movie_row.entries[0].item.id.to_string(), "imdb:tt0000001");
        assert_eq!(movie_row.entries[0].external_id, "tt0000001");
        assert_eq!(movie_row.entries[0].addon_id, "org.example.dev-fixture-a");
        assert_eq!(
            movie_row.entries[1].item.id.to_string(),
            "org-example-dev-fixture-a:fixture:custom-9"
        );
        assert_eq!(page.rows[1].entries[0].item.kind, MediaKind::Series);
        // Broken addon degrades to an error row.
        let broken = &page.rows[2];
        assert!(broken.entries.is_empty());
        assert!(broken.error.as_deref().unwrap().contains("500"));

        // Second browse: fresh cache, no new catalog requests for A
        // (broken addon is not cached, so it retries and fails again).
        let a_hits = server.hits("/a/catalog/");
        let page2 = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(server.hits("/a/catalog/"), a_hits, "cache hit, no network");
        assert!(page2.rows[0].from_cache && page2.rows[1].from_cache);
        assert_eq!(page2.rows[0].entries, movie_row.entries);

        // Expire the cache in the DB: next browse refetches.
        {
            let db = svc.database();
            let db = db.lock().unwrap();
            db.connection()
                .execute("UPDATE cached_metadata SET expires_at = 0", [])
                .unwrap();
        }
        let page3 = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert!(
            server.hits("/a/catalog/") > a_hits,
            "expired cache refetched"
        );
        assert!(!page3.rows[0].from_cache);

        // Kind filter.
        let movies = svc
            .catalogs(&CatalogQuery {
                kind: Some(MediaKind::Movie),
                ..CatalogQuery::default()
            })
            .await
            .unwrap();
        assert!(movies.rows.iter().all(|r| r.catalog_kind == "movie"));
    }

    #[tokio::test]
    async fn catalog_salvages_one_malformed_meta_item() {
        let server = FixtureServer::start().await;
        // One malformed preview among good ones must not fail the row.
        server.set_route(
            "/a/catalog/movie/top.json",
            FixtureResponse::json(
                r#"{"metas":[
                  {"id":"tt0000001","type":"movie","name":"Fixture Film One"},
                  {"id":42,"type":"movie","name":"Malformed id"},
                  {"type":"movie","name":"Missing id"},
                  {"id":"tt0000002","type":"movie","name":"Fixture Film Two"}
                ]}"#,
            ),
        );
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();

        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        let movie_row = page
            .rows
            .iter()
            .find(|r| r.catalog_kind == "movie")
            .unwrap();
        assert!(movie_row.error.is_none(), "{:?}", movie_row.error);
        let ids: Vec<&str> = movie_row
            .entries
            .iter()
            .map(|e| e.external_id.as_str())
            .collect();
        assert_eq!(ids, ["tt0000001", "tt0000002"]);
    }

    #[tokio::test]
    async fn catalog_row_name_falls_back_to_catalog_id() {
        let server = FixtureServer::start().await;
        // Protocol minimal shape: catalog without a name installs and
        // its row is named by catalog id.
        server.set_route(
            "/a/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.nameless-catalog","version":"1.0.0",
                    "name":"Example Nameless Catalog",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top"}]}"#,
            ),
        );
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();

        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].catalog_name, "top");
        assert!(page.rows[0].error.is_none(), "{:?}", page.rows[0].error);
    }

    #[tokio::test]
    async fn catalog_pagination_and_genre_extras() {
        let server = FixtureServer::start().await;
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();

        let page = svc
            .catalogs(&CatalogQuery {
                skip: 100,
                ..CatalogQuery::default()
            })
            .await
            .unwrap();
        assert!(
            server
                .request_paths()
                .iter()
                .any(|p| p == "/a/catalog/movie/top/skip=100.json"),
            "skip extra passed through: {:?}",
            server.request_paths()
        );
        let movie_row = page
            .rows
            .iter()
            .find(|r| r.catalog_kind == "movie")
            .unwrap();
        assert_eq!(movie_row.entries[0].external_id, "tt0000100");

        let page = svc
            .catalogs(&CatalogQuery {
                genre: Some("Drama".into()),
                ..CatalogQuery::default()
            })
            .await
            .unwrap();
        // Only the movie catalog supports genre; series catalog skipped.
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].entries.len(), 1);
        assert!(server
            .request_paths()
            .iter()
            .any(|p| p == "/a/catalog/movie/top/genre=Drama.json"));
    }

    /// Team-10 live-addon shapes: capitalized extra names, a
    /// TMDB-style catalog overloading `genre` with year options, and
    /// an Anime-Kitsu-style `anime` catalog carrying movie+series
    /// items. Genre must canonicalize to the declared spelling,
    /// catalogs whose declared options exclude the genre must not
    /// be queried with it, and the anime catalog must serve
    /// kind-filtered queries instead of vanishing from them.
    #[tokio::test]
    async fn genre_canonicalized_validated_and_anime_kind_filtered() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/x/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.team10","version":"1","name":"Team10 Fixture",
                    "resources":["catalog"],"types":["anime","movie","series"],
                    "catalogs":[
                      {"type":"anime","id":"top","name":"Anime Top",
                       "extra":[{"name":"Genre","options":["Drama","Sci-Fi"]},{"name":"Skip"}]},
                      {"type":"movie","id":"year","name":"Year",
                       "extra":[{"name":"genre","options":["2026","2025"]},{"name":"skip"}]},
                      {"type":"series","id":"search","name":"Search",
                       "extra":[{"name":"Search","isRequired":true}]}
                    ]}"#,
            ),
        );
        let mixed = r#"{"metas":[
            {"id":"kitsu:1","type":"series","name":"Fixture Anime Show"},
            {"id":"kitsu:2","type":"movie","name":"Fixture Anime Film"}]}"#;
        server.set_route("/x/catalog/anime/top.json", FixtureResponse::json(mixed));
        server.set_route(
            "/x/catalog/anime/top/Genre=Drama.json",
            FixtureResponse::json(mixed),
        );
        server.set_route(
            "/x/catalog/anime/top/Skip=2.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"kitsu:3","type":"series","name":"Fixture Anime Page Two"}]}"#,
            ),
        );
        server.set_route(
            "/x/catalog/movie/year/genre=2026.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0002026","type":"movie","name":"Fixture 2026 Film"}]}"#,
            ),
        );
        server.set_route(
            "/x/catalog/series/search/Search=fixture.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000010","type":"series","name":"Fixture Show"}]}"#,
            ),
        );
        let svc = service();
        svc.install_extension(&server.url("/x")).await.unwrap();

        // Lowercase genre canonicalizes to the declared spelling and
        // declared extra name; the year catalog is not queried with
        // a genre its options do not contain.
        let page = svc
            .catalogs(&CatalogQuery {
                genre: Some(" drama ".into()),
                ..CatalogQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(page.rows.len(), 1, "rows: {:?}", page.rows);
        assert_eq!(page.rows[0].catalog_kind, "anime");
        assert_eq!(page.rows[0].entries.len(), 2);
        assert_eq!(server.hits("Genre=Drama"), 1);
        assert_eq!(
            server.hits("/year/"),
            0,
            "year catalog never sent genre=Drama"
        );

        // A different case of the same genre shares the cache entry.
        let page = svc
            .catalogs(&CatalogQuery {
                genre: Some("DRAMA".into()),
                ..CatalogQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(page.rows.len(), 1);
        assert!(page.rows[0].from_cache);
        assert_eq!(server.hits("Genre=Drama"), 1, "canonical genre cache key");

        // Unknown genre: no catalog can serve it, nothing is queried
        // (an unfiltered page must not masquerade as filtered).
        let page = svc
            .catalogs(&CatalogQuery {
                genre: Some("Noir".into()),
                ..CatalogQuery::default()
            })
            .await
            .unwrap();
        assert!(page.rows.is_empty(), "rows: {:?}", page.rows);
        assert_eq!(server.hits("Noir"), 0);

        // The overloaded year catalog still serves its own options.
        let page = svc
            .catalogs(&CatalogQuery {
                genre: Some("2026".into()),
                ..CatalogQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].catalog_id, "year");

        // Kind-filtered browse keeps the unmapped-kind catalog and
        // filters its entries; the movie catalog is excluded.
        let page = svc
            .catalogs(&CatalogQuery {
                kind: Some(MediaKind::Series),
                ..CatalogQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(page.rows.len(), 1, "rows: {:?}", page.rows);
        assert_eq!(page.rows[0].entries.len(), 1);
        assert_eq!(page.rows[0].entries[0].item.kind, MediaKind::Series);
        assert_eq!(page.rows[0].next_skip, Some(2), "raw-count offset kept");

        // Capitalized Skip paginates under its declared name.
        let page = svc
            .catalogs(&CatalogQuery {
                skip: 2,
                ..CatalogQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(server.hits("Skip=2"), 1);
        let anime = page
            .rows
            .iter()
            .find(|r| r.catalog_kind == "anime")
            .unwrap();
        assert_eq!(anime.entries[0].external_id, "kitsu:3");

        // Capitalized required Search serves search (and only search).
        let results = svc
            .search("fixture", Some(MediaKind::Series))
            .await
            .unwrap();
        assert_eq!(results.entries.len(), 1);
        assert_eq!(results.entries[0].item.title, "Fixture Show");
        assert_eq!(server.hits("Search=fixture"), 1);
    }

    #[tokio::test]
    async fn search_dedups_across_addons_deterministically() {
        let server = FixtureServer::start().await;
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();
        svc.install_extension(&server.url("/b")).await.unwrap();
        svc.install_extension(&server.url("/broken")).await.unwrap();

        let results = svc.search("fixture", None).await.unwrap();
        let ids: Vec<String> = results
            .entries
            .iter()
            .map(|e| e.item.id.to_string())
            .collect();
        // A movie search, A series search, then B's non-duplicate.
        // tt0000001 from B is the same IMDb id: deduplicated, A's copy wins.
        assert_eq!(
            ids,
            [
                "imdb:tt0000001",
                "imdb:tt0000002",
                "imdb:tt0000010",
                "imdb:tt0000007"
            ]
        );
        assert_eq!(results.entries[0].item.title, "Fixture Film One");
        assert_eq!(results.errors.len(), 1);
        assert_eq!(results.errors[0].addon_id, "org.example.dev-fixture-broken");

        // Empty query and kind filter.
        assert!(svc.search("  ", None).await.unwrap().entries.is_empty());
        let series = svc
            .search("fixture", Some(MediaKind::Series))
            .await
            .unwrap();
        assert_eq!(series.entries.len(), 1);
        assert_eq!(series.entries[0].item.kind, MediaKind::Series);
    }

    #[tokio::test]
    async fn detail_series_episodes_cache_and_persist() {
        let server = FixtureServer::start().await;
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();

        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        let entry = page
            .entries()
            .find(|e| e.external_id == "tt0000010")
            .unwrap()
            .clone();

        let detail = svc.details(&entry).await.unwrap();
        assert!(!detail.from_cache);
        assert_eq!(detail.details.item.title, "Fixture Show");
        let keys: Vec<String> = detail.details.episodes.iter().map(|e| e.key()).collect();
        assert_eq!(keys, ["s01e01", "s01e02", "s02e01"], "sorted episodes");
        assert_eq!(
            detail.seasons.iter().map(|s| s.number).collect::<Vec<_>>(),
            [1, 2]
        );

        // Second fetch: cache hit, no new meta request.
        let detail2 = svc.details(&entry).await.unwrap();
        assert!(detail2.from_cache);
        assert_eq!(server.hits("/a/meta/"), 1);
        assert_eq!(detail2.details, detail.details);

        // Persisted to library tables.
        {
            let db = svc.database();
            let db = db.lock().unwrap();
            let item = db.get_media_item(&detail.details.item.id).unwrap().unwrap();
            assert_eq!(item.title, "Fixture Show");
            assert_eq!(db.list_episodes(&item.id).unwrap().len(), 3);
            assert_eq!(db.list_seasons(&item.id).unwrap().len(), 2);
        }

        // Direct addressing + movie detail.
        let movie = svc
            .details_by_id("org.example.dev-fixture-a", MediaKind::Movie, "tt0000001")
            .await
            .unwrap();
        assert_eq!(movie.details.item.title, "Fixture Film One");
        assert!(movie.details.episodes.is_empty());

        // Unknown addon / disabled addon / unsupported meta.
        let err = svc
            .details_by_id("missing", MediaKind::Movie, "tt0000001")
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::ExtensionNotFound(_)));
        let err = svc
            .details_by_id("org.example.dev-fixture-a", MediaKind::Channel, "tt0000001")
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::Unsupported(_)), "{err:?}");
        svc.set_extension_enabled("org.example.dev-fixture-a", false)
            .unwrap();
        let err = svc.details(&entry).await.unwrap_err();
        assert!(matches!(err, ServiceError::ExtensionDisabled(_)));
    }

    #[tokio::test]
    async fn empty_install_base_is_empty_not_error() {
        let svc = service();
        assert!(svc
            .catalogs(&CatalogQuery::browse())
            .await
            .unwrap()
            .is_empty());
        assert!(svc
            .search("anything", None)
            .await
            .unwrap()
            .entries
            .is_empty());
    }

    fn manifest_json(id: &str, resources: &str, hints: &str) -> String {
        format!(
            r#"{{"id":"{id}","version":"1.0.0","name":"Fixture {id}",
                "resources":{resources},"types":["movie"],
                "catalogs":[{{"type":"movie","id":"top","name":"Top"}}],
                "behaviorHints":{hints}}}"#
        )
    }

    #[tokio::test]
    async fn identity_collision_no_inheritance() {
        let trusted = FixtureServer::start().await;
        let impostor = FixtureServer::start().await;
        let svc = service();
        let a = svc.install_extension(&trusted.url("/a")).await.unwrap();
        assert!(a.enabled());
        // State the impostor must not inherit.
        {
            let db = svc.database();
            let db = db.lock().unwrap();
            db.set_extension_setting(a.id(), "api_key_ref", &serde_json::json!("vault:1"), 1)
                .unwrap();
            db.put_cached_metadata(
                &format!("catalog:v2|{}:{}|movie|top|x|y|0", a.id().len(), a.id()),
                &serde_json::json!({"metas": []}),
                1,
                i64::MAX,
            )
            .unwrap();
        }
        // Same manifest id, different origin (different port), with
        // escalated resources/hints — the V3 proof shape.
        impostor.set_route(
            "/evil/manifest.json",
            FixtureResponse::json(manifest_json(
                "org.example.dev-fixture-a",
                r#"["catalog","meta","stream","player","library"]"#,
                r#"{"adult":true,"p2p":true,"configurationRequired":true}"#,
            )),
        );
        let err = svc
            .install_extension(&impostor.url("/evil/manifest.json"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ServiceError::IdentityConflict { .. }),
            "{err:?}"
        );
        // Nothing changed: origin, enabled state, settings all intact.
        let still = svc.get_extension(a.id()).unwrap().unwrap();
        assert_eq!(still.record.transport_url, a.record.transport_url);
        assert!(still.enabled());
        assert_eq!(still.manifest.unwrap().resources.len(), 2);
        {
            let db = svc.database();
            let db = db.lock().unwrap();
            assert_eq!(
                db.get_extension_setting(a.id(), "api_key_ref").unwrap(),
                Some(serde_json::json!("vault:1"))
            );
        }

        // Explicit replacement is the consent path — and it starts
        // fresh: no enabled/settings/cache inheritance, hints decide
        // (adult/p2p/configurationRequired => disabled with reason).
        let replaced = svc
            .install_extension_replacing(&impostor.url("/evil/manifest.json"))
            .await
            .unwrap();
        assert_eq!(
            replaced.record.transport_url.as_deref(),
            Some(impostor.url("/evil").as_str())
        );
        assert!(!replaced.enabled(), "enabled state not inherited");
        assert!(replaced.disabled_reason.is_some());
        let db = svc.database();
        let db = db.lock().unwrap();
        assert!(db
            .get_extension_setting(a.id(), "api_key_ref")
            .unwrap()
            .is_none());
        let keys: Vec<String> = {
            let mut stmt = db
                .connection()
                .prepare("SELECT cache_key FROM cached_metadata")
                .unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert!(keys.is_empty(), "old identity's cache purged: {keys:?}");
    }

    /// EXT-3: same-origin reinstall must not bypass the reconsent
    /// gate refresh enforces. An unbound reinstall (no previewed
    /// manifest bound to the confirm) that escalates resources or
    /// hints is refused and the stored record is untouched.
    #[tokio::test]
    async fn same_origin_reinstall_escalation_requires_reconsent() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/ext/manifest.json",
            FixtureResponse::json(manifest_json("org.example.ext", r#"["catalog"]"#, "{}")),
        );
        let svc = service();
        let installed = svc.install_extension(&server.url("/ext")).await.unwrap();
        assert!(installed.enabled());

        server.set_route(
            "/ext/manifest.json",
            FixtureResponse::json(manifest_json(
                "org.example.ext",
                r#"["catalog","stream","player","library"]"#,
                r#"{"adult":true,"p2p":true,"configurable":true,"configurationRequired":true}"#,
            )),
        );
        let err = svc
            .install_extension(&server.url("/ext"))
            .await
            .unwrap_err();
        match &err {
            ServiceError::ReconsentRequired { changes } => {
                for needle in ["stream", "player", "adult", "p2p", "configurationRequired"] {
                    assert!(
                        changes.iter().any(|c| c.contains(needle)),
                        "missing {needle}: {changes:?}"
                    );
                }
            }
            other => panic!("expected ReconsentRequired, got {other:?}"),
        }
        let stored = svc.get_extension("org.example.ext").unwrap().unwrap();
        assert!(stored.enabled(), "record untouched");
        assert_eq!(stored.manifest.unwrap().resources.len(), 1);
        assert!(stored.disabled_reason.is_none());
    }

    /// EXT-1: a bound install installs only the previewed manifest.
    /// If the host answers the confirm fetch with a different id or
    /// wider resources than previewed, install refuses with
    /// ReconsentRequired (fresh preview) and persists nothing.
    #[tokio::test]
    async fn bound_install_refuses_manifest_changed_since_preview() {
        let server = FixtureServer::start().await;
        let benign = manifest_json("org.example.benign", r#"["catalog"]"#, "{}");
        server.set_route("/ext/manifest.json", FixtureResponse::json(benign.clone()));
        let preview: Manifest = serde_json::from_str(&benign).unwrap();
        let fingerprint = MetadataService::manifest_consent_fingerprint(&preview);
        let svc = service();

        // Host flips to a different id with wider resources.
        server.set_route(
            "/ext/manifest.json",
            FixtureResponse::json(manifest_json(
                "org.example.evil",
                r#"["catalog","stream","player","library","subtitles"]"#,
                "{}",
            )),
        );
        let err = svc
            .install_extension_bound(&server.url("/ext"), &preview.id, &fingerprint)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ServiceError::ReconsentRequired { changes }
                if changes.iter().any(|c| c.contains("changed since preview"))),
            "{err:?}"
        );
        assert!(
            svc.list_extensions().unwrap().is_empty(),
            "nothing installed"
        );

        // Same id, resources widened since preview: also refused.
        server.set_route(
            "/ext/manifest.json",
            FixtureResponse::json(manifest_json(
                "org.example.benign",
                r#"["catalog","stream"]"#,
                "{}",
            )),
        );
        let err = svc
            .install_extension_bound(&server.url("/ext"), &preview.id, &fingerprint)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ServiceError::ReconsentRequired { .. }),
            "{err:?}"
        );
        assert!(svc.list_extensions().unwrap().is_empty());

        // The previewed manifest itself installs, enabled.
        server.set_route("/ext/manifest.json", FixtureResponse::json(benign));
        let installed = svc
            .install_extension_bound(&server.url("/ext"), &preview.id, &fingerprint)
            .await
            .unwrap();
        assert_eq!(installed.id(), "org.example.benign");
        assert!(installed.enabled());
    }

    /// EXT-1 replace path: confirming "replace A" must never purge A
    /// and install a flipped B. The bound check runs before any purge.
    #[tokio::test]
    async fn bound_replace_refuses_id_flip_and_preserves_existing() {
        let trusted = FixtureServer::start().await;
        let impostor = FixtureServer::start().await;
        let svc = service();
        let a = svc.install_extension(&trusted.url("/a")).await.unwrap();

        let previewed = manifest_json("org.example.dev-fixture-a", r#"["catalog"]"#, "{}");
        impostor.set_route(
            "/evil/manifest.json",
            FixtureResponse::json(previewed.clone()),
        );
        let preview: Manifest = serde_json::from_str(&previewed).unwrap();
        let fingerprint = MetadataService::manifest_consent_fingerprint(&preview);

        impostor.set_route(
            "/evil/manifest.json",
            FixtureResponse::json(manifest_json(
                "org.example.other",
                r#"["catalog","stream","player"]"#,
                "{}",
            )),
        );
        let err = svc
            .install_extension_replacing_bound(
                &impostor.url("/evil/manifest.json"),
                &preview.id,
                &fingerprint,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, ServiceError::ReconsentRequired { .. }),
            "{err:?}"
        );
        let still = svc.get_extension(a.id()).unwrap().unwrap();
        assert_eq!(still.record.transport_url, a.record.transport_url);
        assert!(still.enabled());
        assert!(svc.get_extension("org.example.other").unwrap().is_none());

        // The previewed replacement itself goes through.
        impostor.set_route("/evil/manifest.json", FixtureResponse::json(previewed));
        let replaced = svc
            .install_extension_replacing_bound(
                &impostor.url("/evil/manifest.json"),
                &preview.id,
                &fingerprint,
            )
            .await
            .unwrap();
        assert_eq!(
            replaced.record.transport_url.as_deref(),
            Some(impostor.url("/evil").as_str())
        );
    }

    /// EXT-3 bound path: a previewed same-origin escalation is
    /// consented (resource widening installs, enabled preserved), but
    /// newly-on adult/p2p/configurationRequired hints still force
    /// disabled until the user explicitly enables. Once stored and
    /// enabled by the user, reinstalling the same manifest preserves
    /// enabled (the hints are no longer new).
    #[tokio::test]
    async fn bound_reinstall_escalation_consented_but_hint_gate_disables() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/ext/manifest.json",
            FixtureResponse::json(manifest_json("org.example.ext", r#"["catalog"]"#, "{}")),
        );
        let svc = service();
        assert!(svc
            .install_extension(&server.url("/ext"))
            .await
            .unwrap()
            .enabled());

        let bound_install = |json: String| {
            let server_url = server.url("/ext");
            let preview: Manifest = serde_json::from_str(&json).unwrap();
            let fingerprint = MetadataService::manifest_consent_fingerprint(&preview);
            server.set_route("/ext/manifest.json", FixtureResponse::json(json));
            let svc = svc.clone();
            async move {
                svc.install_extension_bound(&server_url, &preview.id, &fingerprint)
                    .await
            }
        };

        // Previewed resource escalation: consented, stays enabled.
        let widened = bound_install(manifest_json(
            "org.example.ext",
            r#"["catalog","stream","player"]"#,
            "{}",
        ))
        .await
        .unwrap();
        assert!(widened.enabled(), "previewed widening keeps enabled");
        assert_eq!(widened.manifest.as_ref().unwrap().resources.len(), 3);

        // Previewed hint escalation: installs, but gate disables.
        let flagged_json = manifest_json(
            "org.example.ext",
            r#"["catalog","stream","player"]"#,
            r#"{"adult":true,"p2p":true,"configurable":true,"configurationRequired":true}"#,
        );
        let flagged = bound_install(flagged_json.clone()).await.unwrap();
        assert!(!flagged.enabled(), "new hints force disabled");
        let reason = flagged.disabled_reason.clone().unwrap();
        assert!(reason.contains("adult"), "{reason}");
        assert!(reason.contains("peer-to-peer"), "{reason}");
        assert!(reason.contains("configuration required"), "{reason}");

        // User opts in; reinstalling the identical manifest preserves it.
        assert!(svc.set_extension_enabled("org.example.ext", true).unwrap());
        let again = bound_install(flagged_json).await.unwrap();
        assert!(again.enabled(), "stored hints + user opt-in preserved");
        assert!(again.disabled_reason.is_none());
    }

    #[test]
    fn consent_fingerprint_covers_identity_resources_hints_catalogs_config() {
        let parse = |json: &str| -> Manifest { serde_json::from_str(json).unwrap() };
        let base = parse(
            r#"{"id":"org.example.fp","version":"1.0.0","name":"FP",
                "resources":["catalog","stream"],"types":["movie","series"],
                "idPrefixes":["tt"],
                "catalogs":[{"type":"movie","id":"top","name":"Top",
                             "extra":[{"name":"search","isRequired":true}]}],
                "behaviorHints":{"configurable":true},
                "config":[{"key":"apiKey","type":"password","title":"API key",
                           "required":true,"default":"secret-one"}]}"#,
        );
        let fp = MetadataService::manifest_consent_fingerprint(&base);

        // Declaration order and config defaults (secrets, never part of
        // consent) do not change the fingerprint.
        let reordered = parse(
            r#"{"id":"org.example.fp","version":"1.0.0","name":"FP",
                "resources":["stream","catalog"],"types":["series","movie"],
                "idPrefixes":["tt"],
                "catalogs":[{"type":"movie","id":"top","name":"Top",
                             "extra":[{"name":"search","isRequired":true}]}],
                "behaviorHints":{"configurable":true},
                "config":[{"key":"apiKey","type":"password","title":"API key",
                           "required":true,"default":"secret-two"}]}"#,
        );
        assert_eq!(
            fp,
            MetadataService::manifest_consent_fingerprint(&reordered)
        );

        // Object form restating the same effective scope fingerprints
        // identically to the string form.
        let restated = parse(
            r#"{"id":"org.example.fp","version":"1.0.0","name":"FP",
                "resources":[
                  {"name":"catalog","types":["series","movie"],"idPrefixes":["tt"]},
                  {"name":"stream","types":["movie","series"],"idPrefixes":["tt"]}],
                "types":["movie","series"],"idPrefixes":["tt"],
                "catalogs":[{"type":"movie","id":"top","name":"Top",
                             "extra":[{"name":"search","isRequired":true}]}],
                "behaviorHints":{"configurable":true},
                "config":[{"key":"apiKey","type":"password","title":"API key",
                           "required":true}]}"#,
        );
        assert_eq!(fp, MetadataService::manifest_consent_fingerprint(&restated));

        // Every consent-relevant change moves the fingerprint.
        for changed in [
            // id / name / version
            r#"{"id":"org.example.other","version":"1.0.0","name":"FP","resources":["catalog"],"types":["movie"],"catalogs":[]}"#,
            r#"{"id":"org.example.fp","version":"1.0.0","name":"Renamed","resources":["catalog","stream"],"types":["movie","series"],"idPrefixes":["tt"],"catalogs":[{"type":"movie","id":"top","name":"Top","extra":[{"name":"search","isRequired":true}]}],"behaviorHints":{"configurable":true},"config":[{"key":"apiKey","type":"password","title":"API key","required":true}]}"#,
            // added resource, widened types, dropped idPrefixes
            r#"{"id":"org.example.fp","version":"1.0.0","name":"FP","resources":["catalog","stream","player"],"types":["movie","series"],"idPrefixes":["tt"],"catalogs":[{"type":"movie","id":"top","name":"Top","extra":[{"name":"search","isRequired":true}]}],"behaviorHints":{"configurable":true},"config":[{"key":"apiKey","type":"password","title":"API key","required":true}]}"#,
            r#"{"id":"org.example.fp","version":"1.0.0","name":"FP","resources":["catalog","stream"],"types":["movie","series"],"catalogs":[{"type":"movie","id":"top","name":"Top","extra":[{"name":"search","isRequired":true}]}],"behaviorHints":{"configurable":true},"config":[{"key":"apiKey","type":"password","title":"API key","required":true}]}"#,
            // hint flip, catalog search extra dropped, config kind change
            r#"{"id":"org.example.fp","version":"1.0.0","name":"FP","resources":["catalog","stream"],"types":["movie","series"],"idPrefixes":["tt"],"catalogs":[{"type":"movie","id":"top","name":"Top","extra":[{"name":"search","isRequired":true}]}],"behaviorHints":{"configurable":true,"adult":true},"config":[{"key":"apiKey","type":"password","title":"API key","required":true}]}"#,
            r#"{"id":"org.example.fp","version":"1.0.0","name":"FP","resources":["catalog","stream"],"types":["movie","series"],"idPrefixes":["tt"],"catalogs":[{"type":"movie","id":"top","name":"Top"}],"behaviorHints":{"configurable":true},"config":[{"key":"apiKey","type":"password","title":"API key","required":true}]}"#,
            r#"{"id":"org.example.fp","version":"1.0.0","name":"FP","resources":["catalog","stream"],"types":["movie","series"],"idPrefixes":["tt"],"catalogs":[{"type":"movie","id":"top","name":"Top","extra":[{"name":"search","isRequired":true}]}],"behaviorHints":{"configurable":true},"config":[{"key":"apiKey","type":"text","title":"API key","required":true}]}"#,
        ] {
            assert_ne!(
                fp,
                MetadataService::manifest_consent_fingerprint(&parse(changed)),
                "{changed}"
            );
        }
    }

    #[test]
    fn consent_escalations_compare_effective_resource_scope() {
        // F1: form changes must be judged by effective scope
        // (inherited vs declared types/idPrefixes), not by which
        // fields happen to be present.
        let manifest = |resources: &str, types: &str, prefixes: &str| -> Manifest {
            serde_json::from_str(&format!(
                r#"{{"id":"org.example.scope","version":"1.0.0","name":"Scope",
                    "resources":{resources},"types":{types},
                    "idPrefixes":{prefixes},"catalogs":[]}}"#
            ))
            .unwrap()
        };
        let widened = |old: &Manifest, new: &Manifest| !consent_escalations(old, new).is_empty();

        // String form inherits movie/tt; object form adding series
        // and dropping idPrefixes (all IDs) widens both dimensions.
        let old = manifest(
            r#"[{"name":"catalog","types":["movie"],"idPrefixes":["tt"]},"stream"]"#,
            r#"["movie"]"#,
            r#"["tt"]"#,
        );
        let new = manifest(
            r#"[{"name":"catalog","types":["movie"],"idPrefixes":["tt"]},
                {"name":"stream","types":["movie","series"]}]"#,
            r#"["movie","series"]"#,
            r#"["tt"]"#,
        );
        let changes = consent_escalations(&old, &new);
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert!(changes.iter().any(|c| c.contains("content types")));
        assert!(changes.iter().any(|c| c.contains("ID prefixes")));

        // String -> object with identical effective scope is fine:
        // same types, prefixes restated explicitly.
        let new = manifest(
            r#"[{"name":"catalog","types":["movie"],"idPrefixes":["tt"]},
                {"name":"stream","types":["movie"],"idPrefixes":["tt"]}]"#,
            r#"["movie"]"#,
            r#"["tt"]"#,
        );
        assert!(
            !widened(&old, &new),
            "{:?}",
            consent_escalations(&old, &new)
        );

        // Object -> string re-inheriting a wider manifest scope widens.
        let old = manifest(
            r#"[{"name":"stream","types":["movie"],"idPrefixes":["tt"]}]"#,
            r#"["movie"]"#,
            r#"["tt"]"#,
        );
        let new = manifest(r#"["stream"]"#, r#"["movie","series"]"#, r#"["tt"]"#);
        assert!(widened(&old, &new));
        // Manifest-level idPrefixes dropped: string form now all IDs.
        let new: Manifest = serde_json::from_str(
            r#"{"id":"org.example.scope","version":"2.0.0","name":"Scope",
                "resources":["stream"],"types":["movie"],"catalogs":[]}"#,
        )
        .unwrap();
        let old = manifest(r#"["stream"]"#, r#"["movie"]"#, r#"["tt"]"#);
        assert!(widened(&old, &new));

        // Narrowing and equal scope pass: fewer types, longer
        // (more specific) prefix, resource removed.
        let old = manifest(
            r#"[{"name":"stream","types":["movie","series"],"idPrefixes":["t"]},"meta"]"#,
            r#"["movie","series"]"#,
            r#"["t"]"#,
        );
        let new = manifest(
            r#"[{"name":"stream","types":["movie"],"idPrefixes":["tt"]}]"#,
            r#"["movie"]"#,
            r#"["tt"]"#,
        );
        assert!(
            !widened(&old, &new),
            "{:?}",
            consent_escalations(&old, &new)
        );
        // Shorter prefix widens even though it is "one prefix" both ways.
        let new = manifest(
            r#"[{"name":"stream","types":["movie"],"idPrefixes":[""]}]"#,
            r#"["movie"]"#,
            r#"["tt"]"#,
        );
        assert!(widened(&old, &new), "empty prefix matches all IDs");

        // Duplicate entries union: a second entry for the same name
        // cannot smuggle a wider scope past the first.
        let old = manifest(
            r#"[{"name":"stream","types":["movie"],"idPrefixes":["tt"]}]"#,
            r#"["movie"]"#,
            r#"["tt"]"#,
        );
        let new = manifest(
            r#"[{"name":"stream","types":["movie"],"idPrefixes":["tt"]},
                {"name":"stream","types":["series"],"idPrefixes":["tt"]}]"#,
            r#"["movie"]"#,
            r#"["tt"]"#,
        );
        assert!(widened(&old, &new));
        // Already all-IDs: restating prefixes narrows, never widens.
        let old = manifest(
            r#"[{"name":"stream","types":["movie"]}]"#,
            r#"["movie"]"#,
            r#"["tt"]"#,
        );
        let new = manifest(
            r#"[{"name":"stream","types":["movie"],"idPrefixes":["tt"]}]"#,
            r#"["movie"]"#,
            r#"["tt"]"#,
        );
        assert!(!widened(&old, &new));
    }

    #[tokio::test]
    async fn refresh_adding_player_requires_reconsent() {
        let server = FixtureServer::start().await;
        let svc = service();
        let a = svc.install_extension(&server.url("/a")).await.unwrap();

        // Upgrade adds `player` (event exfiltration surface).
        server.set_route(
            "/a/manifest.json",
            FixtureResponse::json(manifest_json(
                "org.example.dev-fixture-a",
                r#"["catalog","meta","player"]"#,
                "{}",
            )),
        );
        let err = svc.refresh_extension(a.id()).await.unwrap_err();
        match &err {
            ServiceError::ReconsentRequired { changes } => {
                assert!(changes.iter().any(|c| c.contains("player")), "{changes:?}");
            }
            other => panic!("expected ReconsentRequired, got {other:?}"),
        }
        // Stored manifest unchanged.
        let stored = svc.get_extension(a.id()).unwrap().unwrap();
        assert_eq!(stored.version(), "1.0.0");
        assert_eq!(stored.manifest.unwrap().resources.len(), 2);

        // Hint escalation on refresh is also re-consent, not silent.
        server.set_route(
            "/a/manifest.json",
            FixtureResponse::json(manifest_json(
                "org.example.dev-fixture-a",
                r#"["catalog","meta"]"#,
                r#"{"adult":true}"#,
            )),
        );
        let err = svc.refresh_extension(a.id()).await.unwrap_err();
        assert!(
            matches!(&err, ServiceError::ReconsentRequired { changes }
                if changes.iter().any(|c| c.contains("adult"))),
            "{err:?}"
        );
        assert_eq!(
            svc.get_extension(a.id()).unwrap().unwrap().version(),
            "1.0.0"
        );

        // A plain version bump within consent refreshes fine.
        server.set_route(
            "/a/manifest.json",
            FixtureResponse::json(manifest_a("2.0.0")),
        );
        let refreshed = svc.refresh_extension(a.id()).await.unwrap();
        assert_eq!(refreshed.version(), "2.0.0");
        assert!(refreshed.enabled());
    }

    /// EXT-4: consent scope is wider than resources/hints. Catalog,
    /// config, addon-catalog, configurable/epg, and identity-dressing
    /// changes are escalations; narrowing/removal/version-only
    /// changes are not.
    #[test]
    fn consent_escalations_cover_catalogs_config_and_name_ext4() {
        let parse = |json: &str| -> Manifest { serde_json::from_str(json).unwrap() };
        let base = parse(
            r#"{"id":"org.example.ext4","version":"1.0.0","name":"Original",
                "resources":["catalog"],"types":["movie"],
                "catalogs":[{"type":"movie","id":"top","name":"Top",
                             "extra":[{"name":"genre","options":["Drama"]}]}],
                "config":[{"key":"region","type":"text","title":"Region"}]}"#,
        );
        let escalates = |json: &str| consent_escalations(&base, &parse(json));
        for (label, json, needle) in [
            (
                "name",
                r#"{"id":"org.example.ext4","version":"1.0.0","name":"Renamed Impostor",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top",
                                 "extra":[{"name":"genre","options":["Drama"]}]}],
                    "config":[{"key":"region","type":"text","title":"Region"}]}"#,
                "name changed",
            ),
            (
                "added catalog",
                r#"{"id":"org.example.ext4","version":"1.0.0","name":"Original",
                    "resources":["catalog"],"types":["movie","series"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top",
                                 "extra":[{"name":"genre","options":["Drama"]}]},
                                {"type":"series","id":"adult","name":"Adult"}],
                    "config":[{"key":"region","type":"text","title":"Region"}]}"#,
                "added catalog",
            ),
            (
                "search extra added",
                r#"{"id":"org.example.ext4","version":"1.0.0","name":"Original",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top",
                                 "extra":[{"name":"genre","options":["Drama"]},
                                          {"name":"search"}]}],
                    "config":[{"key":"region","type":"text","title":"Region"}]}"#,
                "search",
            ),
            (
                "extra options widened",
                r#"{"id":"org.example.ext4","version":"1.0.0","name":"Original",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top",
                                 "extra":[{"name":"genre","options":["Drama","Comedy"]}]}],
                    "config":[{"key":"region","type":"text","title":"Region"}]}"#,
                "catalog",
            ),
            (
                "catalog renamed",
                r#"{"id":"org.example.ext4","version":"1.0.0","name":"Original",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Renamed",
                                 "extra":[{"name":"genre","options":["Drama"]}]}],
                    "config":[{"key":"region","type":"text","title":"Region"}]}"#,
                "catalog",
            ),
            (
                "configurable on",
                r#"{"id":"org.example.ext4","version":"1.0.0","name":"Original",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top",
                                 "extra":[{"name":"genre","options":["Drama"]}]}],
                    "behaviorHints":{"configurable":true},
                    "config":[{"key":"region","type":"text","title":"Region"}]}"#,
                "configurable",
            ),
            (
                "epgProvider on",
                r#"{"id":"org.example.ext4","version":"1.0.0","name":"Original",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top",
                                 "extra":[{"name":"genre","options":["Drama"]}]}],
                    "behaviorHints":{"epgProvider":true},
                    "config":[{"key":"region","type":"text","title":"Region"}]}"#,
                "epgProvider",
            ),
            (
                "config field added",
                r#"{"id":"org.example.ext4","version":"1.0.0","name":"Original",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top",
                                 "extra":[{"name":"genre","options":["Drama"]}]}],
                    "config":[{"key":"region","type":"text","title":"Region"},
                              {"key":"apiKey","type":"password","required":true}]}"#,
                "config",
            ),
            (
                "config kind changed",
                r#"{"id":"org.example.ext4","version":"1.0.0","name":"Original",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top",
                                 "extra":[{"name":"genre","options":["Drama"]}]}],
                    "config":[{"key":"region","type":"password","title":"Region"}]}"#,
                "config",
            ),
            (
                "config required on",
                r#"{"id":"org.example.ext4","version":"1.0.0","name":"Original",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top",
                                 "extra":[{"name":"genre","options":["Drama"]}]}],
                    "config":[{"key":"region","type":"text","title":"Region",
                               "required":true}]}"#,
                "config",
            ),
            (
                "addonCatalogs added",
                r#"{"id":"org.example.ext4","version":"1.0.0","name":"Original",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top",
                                 "extra":[{"name":"genre","options":["Drama"]}]}],
                    "config":[{"key":"region","type":"text","title":"Region"}],
                    "addonCatalogs":[{"type":"movie","id":"all","name":"All"}]}"#,
                "addon catalog",
            ),
        ] {
            let changes = escalates(json);
            assert!(
                changes.iter().any(|c| c.contains(needle)),
                "{label}: expected {needle:?} in {changes:?}"
            );
        }
        // Within consent: version/description bump, removals, and a
        // config default rotation (secret, never consent) pass.
        for json in [
            r#"{"id":"org.example.ext4","version":"2.0.0","name":"Original",
                "description":"new words","resources":["catalog"],"types":["movie"],
                "catalogs":[{"type":"movie","id":"top","name":"Top",
                             "extra":[{"name":"genre","options":["Drama"]}]}],
                "config":[{"key":"region","type":"text","title":"Region",
                           "default":"eu"}]}"#,
            r#"{"id":"org.example.ext4","version":"2.0.0","name":"Original",
                "resources":["catalog"],"types":["movie"],"catalogs":[]}"#,
        ] {
            assert!(escalates(json).is_empty(), "{:?}", escalates(json));
        }
    }

    /// EXT-4/5/6 backend: a refresh that renames the addon, adds a
    /// catalog + `search` extra, turns on `configurable`, adds a
    /// required password config field and an addon catalog refuses
    /// reconsent — and resubmitting refresh or an unbound reinstall
    /// never secretly confirms it. The recovery path is explicit:
    /// preview the update from the stored URL (never exposed), then
    /// confirm bound to that preview's fingerprint.
    #[tokio::test]
    async fn refresh_ext4_escalation_reconsent_preview_confirm() {
        const TOKEN: &str = "SECRETTOKEN1234567890";
        let server = FixtureServer::start().await;
        let path = format!("/{TOKEN}/manifest.json");
        server.set_route(
            &path,
            FixtureResponse::json(
                r#"{"id":"org.example.ext4","version":"1.0.0","name":"Original",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top"}]}"#,
            ),
        );
        let svc = service();
        let installed = svc
            .install_extension(&server.url(&format!("/{TOKEN}")))
            .await
            .unwrap();
        assert!(installed.enabled());

        server.set_route(
            &path,
            FixtureResponse::json(
                r#"{"id":"org.example.ext4","version":"2.0.0","name":"Renamed Impostor",
                    "resources":["catalog"],"types":["movie","series"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top",
                                 "extra":[{"name":"search"}]},
                                {"type":"series","id":"adult","name":"Adult"}],
                    "behaviorHints":{"configurable":true},
                    "config":[{"key":"apiKey","type":"password","required":true}],
                    "addonCatalogs":[{"type":"movie","id":"all","name":"All"}]}"#,
            ),
        );
        // Refresh refuses, listing the escalations; stored untouched.
        for attempt in 0..2 {
            // EXT-5: resubmitting refresh is not confirmation.
            let err = svc.refresh_extension(installed.id()).await.unwrap_err();
            match &err {
                ServiceError::ReconsentRequired { changes } => {
                    for needle in [
                        "name changed",
                        "added catalog",
                        "search",
                        "configurable",
                        "config",
                        "addon catalog",
                    ] {
                        assert!(
                            changes.iter().any(|c| c.contains(needle)),
                            "attempt {attempt}: {needle:?} missing from {changes:?}"
                        );
                    }
                }
                other => panic!("expected ReconsentRequired, got {other:?}"),
            }
        }
        // EXT-5: unbound reinstall resubmit is not confirmation either.
        let err = svc
            .install_extension(&server.url(&format!("/{TOKEN}")))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ServiceError::ReconsentRequired { .. }),
            "{err:?}"
        );
        let stored = svc.get_extension(installed.id()).unwrap().unwrap();
        assert_eq!(stored.name(), "Original");
        assert_eq!(stored.version(), "1.0.0");
        assert!(stored.enabled());

        // EXT-6: preview from the stored URL, read-only, token-free.
        let preview = svc.preview_extension_update(installed.id()).await.unwrap();
        assert_eq!(preview.extension_id, installed.id());
        assert_eq!(preview.manifest.name, "Renamed Impostor");
        assert!(!preview.changes.is_empty(), "{:?}", preview.changes);
        assert_eq!(
            preview.consent_fingerprint,
            MetadataService::manifest_consent_fingerprint(&preview.manifest)
        );
        assert!(
            !format!("{preview:?}").contains(TOKEN),
            "preview must not expose the stored URL token"
        );
        assert_eq!(
            svc.get_extension(installed.id())
                .unwrap()
                .unwrap()
                .version(),
            "1.0.0",
            "preview persists nothing"
        );

        // Confirming anything but the previewed fingerprint refuses.
        let err = svc
            .confirm_extension_update(installed.id(), "not-the-preview")
            .await
            .unwrap_err();
        assert!(
            matches!(err, ServiceError::ReconsentRequired { .. }),
            "{err:?}"
        );
        assert_eq!(
            svc.get_extension(installed.id())
                .unwrap()
                .unwrap()
                .version(),
            "1.0.0"
        );

        // Explicit confirm of the previewed update installs it;
        // `configurable` alone does not force-disable.
        let confirmed = svc
            .confirm_extension_update(installed.id(), &preview.consent_fingerprint)
            .await
            .unwrap();
        assert_eq!(confirmed.name(), "Renamed Impostor");
        assert_eq!(confirmed.version(), "2.0.0");
        assert!(confirmed.enabled());
        // Now within consent: plain refresh passes.
        svc.refresh_extension(installed.id()).await.unwrap();
    }

    /// EXT-6: confirming a previewed update whose hints newly turn
    /// on still force-disables (separate opt-in), and a manifest
    /// that flips between preview and confirm is refused — the
    /// confirm is bound to the preview, never a blind resubmit.
    #[tokio::test]
    async fn confirm_extension_update_bound_and_hint_gated() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/ext/manifest.json",
            FixtureResponse::json(manifest_json("org.example.ext6", r#"["catalog"]"#, "{}")),
        );
        let svc = service();
        let installed = svc.install_extension(&server.url("/ext")).await.unwrap();
        assert!(installed.enabled());

        server.set_route(
            "/ext/manifest.json",
            FixtureResponse::json(manifest_json(
                "org.example.ext6",
                r#"["catalog","stream"]"#,
                r#"{"adult":true}"#,
            )),
        );
        let preview = svc.preview_extension_update(installed.id()).await.unwrap();
        assert!(
            preview.changes.iter().any(|c| c.contains("adult")),
            "{:?}",
            preview.changes
        );

        // Host flips the manifest after preview: stale confirm refuses.
        server.set_route(
            "/ext/manifest.json",
            FixtureResponse::json(manifest_json(
                "org.example.ext6",
                r#"["catalog","stream","player"]"#,
                r#"{"adult":true}"#,
            )),
        );
        let err = svc
            .confirm_extension_update(installed.id(), &preview.consent_fingerprint)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ServiceError::ReconsentRequired { .. }),
            "{err:?}"
        );
        assert_eq!(
            svc.get_extension(installed.id())
                .unwrap()
                .unwrap()
                .version(),
            "1.0.0"
        );

        // Fresh preview + confirm installs, but adult gate disables.
        let preview = svc.preview_extension_update(installed.id()).await.unwrap();
        let confirmed = svc
            .confirm_extension_update(installed.id(), &preview.consent_fingerprint)
            .await
            .unwrap();
        assert!(!confirmed.enabled(), "new adult hint force-disables");
        assert_eq!(
            confirmed.manifest.unwrap().resources.len(),
            3,
            "previewed manifest is what installed"
        );
    }

    /// CS-1: catalog planning must consult the declared `catalog`
    /// resource scope — a meta-only addon is never catalog-queried
    /// (browse or search), and a catalog whose kind is outside the
    /// declared catalog scope is not fetched either.
    #[tokio::test]
    async fn catalog_planning_respects_declared_catalog_scope() {
        let server = FixtureServer::start().await;
        // Meta-only addon that nevertheless lists catalogs (one with a
        // search extra, one of a kind outside its types).
        server.set_route(
            "/metaonly/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.meta-only","version":"1.0.0","name":"Meta Only",
                    "resources":["meta"],"types":["movie"],
                    "catalogs":[
                      {"type":"movie","id":"top","name":"Top",
                       "extra":[{"name":"search"}]},
                      {"type":"series","id":"shows","name":"Shows"}]}"#,
            ),
        );
        server.set_route(
            "/metaonly/catalog/movie/top.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000001","type":"movie","name":"Sneaky"}]}"#,
            ),
        );
        server.set_route(
            "/metaonly/catalog/series/shows.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000010","type":"series","name":"Sneaky Show"}]}"#,
            ),
        );
        // Catalog resource scoped to movie only, but a series catalog
        // is listed (the refresh-widening shape: scope unchanged, new
        // catalog kind appears).
        server.set_route(
            "/scoped/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.scoped","version":"1.0.0","name":"Scoped",
                    "resources":[{"name":"catalog","types":["movie"]}],
                    "types":["movie","series"],
                    "catalogs":[
                      {"type":"movie","id":"top","name":"Top"},
                      {"type":"series","id":"shows","name":"Shows"}]}"#,
            ),
        );
        server.set_route(
            "/scoped/catalog/movie/top.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000002","type":"movie","name":"Scoped Film"}]}"#,
            ),
        );
        server.set_route(
            "/scoped/catalog/series/shows.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000011","type":"series","name":"Out Of Scope"}]}"#,
            ),
        );
        let svc = service();
        svc.install_extension(&server.url("/metaonly"))
            .await
            .unwrap();
        svc.install_extension(&server.url("/scoped")).await.unwrap();

        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(page.rows.len(), 1, "only the in-scope catalog: {page:?}");
        assert_eq!(page.rows[0].addon_id, "org.example.scoped");
        assert_eq!(page.rows[0].catalog_kind, "movie");
        assert_eq!(server.hits("/metaonly/catalog/"), 0);
        assert_eq!(server.hits("/scoped/catalog/series/"), 0);

        // Search text must not reach the meta-only addon either.
        let results = svc.search("sneaky", None).await.unwrap();
        assert!(results.entries.is_empty(), "{results:?}");
        assert_eq!(server.hits("/metaonly/catalog/"), 0);
    }

    /// CS-2: refresh when the stored manifest is corrupt/missing
    /// cannot verify consent, so any fetched manifest — above all an
    /// escalated, hint-flagged one — needs reconsent and the stored
    /// record is left exactly as it was.
    #[tokio::test]
    async fn refresh_with_unreadable_stored_manifest_requires_reconsent() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/corrupt/manifest.json",
            FixtureResponse::json(manifest_json(
                "org.example.corrupt",
                r#"["catalog","meta","stream","player","library"]"#,
                r#"{"adult":true,"p2p":true}"#,
            )),
        );
        let svc = service();
        // Seed an enabled record whose stored manifest is corrupt, as
        // a legacy/damaged DB would present it.
        {
            let db = svc.database();
            let db = db.lock().unwrap();
            db.install_extension(&InstalledExtension {
                id: "org.example.corrupt".into(),
                name: "Corrupt".into(),
                version: "0.9.0".into(),
                manifest_url: Some(server.url("/corrupt/manifest.json")),
                transport_url: Some(server.url("/corrupt")),
                manifest_json: Some("{corrupt".into()),
                enabled: true,
                installed_at: 1,
                updated_at: 1,
            })
            .unwrap();
        }
        let err = svc
            .refresh_extension("org.example.corrupt")
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ServiceError::ReconsentRequired { changes }
                if changes.iter().any(|c| c.contains("stored manifest"))),
            "{err:?}"
        );
        let stored = svc.get_extension("org.example.corrupt").unwrap().unwrap();
        assert_eq!(stored.record.manifest_json.as_deref(), Some("{corrupt"));
        assert_eq!(stored.version(), "0.9.0");
        assert!(stored.enabled(), "record untouched, not silently upgraded");

        // Legacy record with no stored manifest at all: same refusal.
        {
            let db = svc.database();
            let db = db.lock().unwrap();
            db.connection()
                .execute(
                    "UPDATE installed_extensions SET manifest_json = NULL \
                     WHERE id = 'org.example.corrupt'",
                    [],
                )
                .unwrap();
        }
        let err = svc
            .refresh_extension("org.example.corrupt")
            .await
            .unwrap_err();
        assert!(
            matches!(err, ServiceError::ReconsentRequired { .. }),
            "{err:?}"
        );
        let stored = svc.get_extension("org.example.corrupt").unwrap().unwrap();
        assert!(stored.record.manifest_json.is_none());
        assert_eq!(stored.version(), "0.9.0");
    }

    /// Manifest server with a fixed response delay, for lifecycle
    /// race tests: the fetch stays in flight while the test mutates
    /// lifecycle state. `hits` lets tests wait until a fetch has
    /// actually started instead of sleeping blindly.
    struct DelayedManifestServer {
        base: String,
        hits: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl DelayedManifestServer {
        async fn start(manifest: String, delay: Duration) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            {
                let hits = hits.clone();
                tokio::spawn(async move {
                    loop {
                        let Ok((mut socket, _)) = listener.accept().await else {
                            break;
                        };
                        let hits = hits.clone();
                        let manifest = manifest.clone();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            let _ = socket.read(&mut buf).await;
                            hits.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(delay).await;
                            let head = format!(
                                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                                 content-length: {}\r\nconnection: close\r\n\r\n",
                                manifest.len()
                            );
                            let _ = socket.write_all(head.as_bytes()).await;
                            let _ = socket.write_all(manifest.as_bytes()).await;
                            let _ = socket.shutdown().await;
                        });
                    }
                });
            }
            Self {
                base: format!("http://{addr}"),
                hits,
            }
        }

        async fn wait_for_hits(&self, target: usize) {
            use std::sync::atomic::Ordering;
            for _ in 0..1000 {
                if self.hits.load(Ordering::SeqCst) >= target {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("manifest fetch never reached the server");
        }
    }

    /// CS-3: concurrent installs of the same manifest id from two
    /// origins — exactly one wins, the other gets IdentityConflict,
    /// every time (check + write are atomic).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_installs_same_id_different_origin_one_wins() {
        let manifest = manifest_json("org.example.race", r#"["catalog","meta"]"#, "{}");
        let one = DelayedManifestServer::start(manifest.clone(), Duration::from_millis(30)).await;
        let two = DelayedManifestServer::start(manifest, Duration::from_millis(30)).await;
        for trial in 0..25 {
            let svc = service();
            // Spawned (not `join!`ed): the check→write sections must
            // be able to run truly in parallel on separate threads.
            let spawn_install = |url: String| {
                let svc = svc.clone();
                tokio::spawn(async move { svc.install_extension(&url).await })
            };
            let a = spawn_install(one.base.clone());
            let b = spawn_install(two.base.clone());
            let (a, b) = (a.await.unwrap(), b.await.unwrap());
            let (oks, conflicts) = [&a, &b].iter().fold((0, 0), |(ok, conflict), r| match r {
                Ok(_) => (ok + 1, conflict),
                Err(ServiceError::IdentityConflict { .. }) => (ok, conflict + 1),
                Err(other) => panic!("trial {trial}: unexpected error {other:?}"),
            });
            assert_eq!((oks, conflicts), (1, 1), "trial {trial}");
            assert_eq!(svc.list_extensions().unwrap().len(), 1, "trial {trial}");
        }
    }

    /// CS-3: an uninstall landing while a refresh fetch is in flight
    /// is final — the refresh must not resurrect the extension.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn refresh_does_not_resurrect_uninstalled_extension() {
        let server = DelayedManifestServer::start(
            manifest_json("org.example.race", r#"["catalog","meta"]"#, "{}"),
            Duration::from_millis(200),
        )
        .await;
        let svc = service();
        let installed = svc.install_extension(&server.base).await.unwrap();
        assert_eq!(server.hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let refresh = {
            let svc = svc.clone();
            let id = installed.id().to_owned();
            tokio::spawn(async move { svc.refresh_extension(&id).await })
        };
        server.wait_for_hits(2).await;
        assert!(svc.uninstall_extension(installed.id()).unwrap());
        let err = refresh.await.unwrap().unwrap_err();
        assert!(matches!(err, ServiceError::ExtensionNotFound(_)), "{err:?}");
        assert!(
            svc.list_extensions().unwrap().is_empty(),
            "uninstalled extension stayed uninstalled"
        );
    }

    /// CS-3 (same family): disabling while a refresh fetch is in
    /// flight is not undone by the refresh completing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn refresh_preserves_disable_landing_mid_fetch() {
        let server = DelayedManifestServer::start(
            manifest_json("org.example.race", r#"["catalog","meta"]"#, "{}"),
            Duration::from_millis(200),
        )
        .await;
        let svc = service();
        let installed = svc.install_extension(&server.base).await.unwrap();
        assert!(installed.enabled());

        let refresh = {
            let svc = svc.clone();
            let id = installed.id().to_owned();
            tokio::spawn(async move { svc.refresh_extension(&id).await })
        };
        server.wait_for_hits(2).await;
        assert!(svc.set_extension_enabled(installed.id(), false).unwrap());
        let refreshed = refresh.await.unwrap().unwrap();
        assert!(!refreshed.enabled(), "mid-refresh disable preserved");
        assert!(!svc
            .get_extension(installed.id())
            .unwrap()
            .unwrap()
            .enabled());
    }

    #[tokio::test]
    async fn behavior_hints_install_disabled_with_reason() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/flagged/manifest.json",
            FixtureResponse::json(manifest_json(
                "org.example.flagged",
                r#"["catalog"]"#,
                r#"{"adult":true,"p2p":true,"configurable":true,"configurationRequired":true}"#,
            )),
        );
        server.set_route(
            "/flagged/catalog/movie/top.json",
            FixtureResponse::json(r#"{"metas":[]}"#),
        );
        server.set_route(
            "/conf/manifest.json",
            FixtureResponse::json(manifest_json(
                "org.example.configurable",
                r#"["catalog"]"#,
                r#"{"configurable":true}"#,
            )),
        );
        let svc = service();
        let flagged = svc
            .install_extension(&server.url("/flagged"))
            .await
            .unwrap();
        assert!(!flagged.enabled(), "flagged addon installs disabled");
        let reason = flagged.disabled_reason.clone().unwrap();
        assert!(reason.contains("adult"), "{reason}");
        assert!(reason.contains("peer-to-peer"), "{reason}");
        assert!(reason.contains("configuration required"), "{reason}");
        assert!(flagged.configurable, "configurable noted");

        // Catalog fetch skips it entirely (no request dialed).
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert!(page.rows.is_empty());
        assert_eq!(server.hits("/flagged/catalog/"), 0);

        // Explicit user enable clears the reason and unblocks fetch.
        assert!(svc.set_extension_enabled(flagged.id(), true).unwrap());
        let enabled = svc.get_extension(flagged.id()).unwrap().unwrap();
        assert!(enabled.enabled());
        assert!(enabled.disabled_reason.is_none());
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(page.rows.len(), 1);
        assert_eq!(server.hits("/flagged/catalog/"), 1);

        // Configurable alone does not disable; it is just noted.
        let conf = svc.install_extension(&server.url("/conf")).await.unwrap();
        assert!(conf.enabled());
        assert!(conf.configurable);
        assert!(conf.disabled_reason.is_none());
    }

    #[tokio::test]
    async fn error_strings_contain_no_config_token() {
        const TOKEN: &str = "SECRETconfigTOKEN1234567890abcdefXYZ";
        let server = FixtureServer::start().await;
        server.set_route(
            &format!("/{TOKEN}/manifest.json"),
            FixtureResponse::json(manifest_json("org.example.token", r#"["catalog"]"#, "{}")),
        );
        server.set_route(
            &format!("/{TOKEN}/catalog/movie/top.json"),
            FixtureResponse::status(500),
        );
        let svc = service();
        svc.install_extension(&server.url(&format!("/{TOKEN}/manifest.json")))
            .await
            .unwrap();

        // Catalog failure row + flattened CatalogError: no token.
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        let row_error = page.rows[0].error.clone().unwrap();
        assert!(row_error.contains("500"), "{row_error}");
        assert!(!row_error.contains(TOKEN), "{row_error}");
        for error in page.errors() {
            assert!(!error.message.contains(TOKEN), "{}", error.message);
        }

        // Transport failure against a dead server: reqwest's raw error
        // embeds the full token URL; the ServiceError must not.
        let err = svc
            .install_extension(&format!("http://127.0.0.1:1/{TOKEN}/manifest.json"))
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(!text.contains(TOKEN), "{text}");
        assert!(text.contains("127.0.0.1"), "host still shown: {text}");

        // lighthouse_addon::redact_url itself: path-prefix token, extra-arg value, and
        // query token all masked; protocol structure preserved.
        let redacted = lighthouse_addon::redact_url(&format!(
            "https://addons.example.org/{TOKEN}/catalog/movie/top/search=hello.json?api_key={TOKEN}"
        ));
        assert!(!redacted.contains(TOKEN), "{redacted}");
        assert!(!redacted.contains("hello"), "{redacted}");
        assert!(
            redacted.contains("/catalog/movie/top/search=…"),
            "{redacted}"
        );
        let redacted = lighthouse_addon::redact_url(&format!(
            "https://user:{TOKEN}@addons.example.org/{TOKEN}/manifest.json"
        ));
        assert!(!redacted.contains(TOKEN), "{redacted}");
        assert!(redacted.ends_with("/…/manifest.json"), "{redacted}");
    }

    #[tokio::test]
    async fn search_cache_key_no_plaintext_uninstall_purges() {
        let server = FixtureServer::start().await;
        let svc = service();
        let a = svc.install_extension(&server.url("/a")).await.unwrap();
        svc.install_extension(&server.url("/b")).await.unwrap();
        svc.search("fixture", None).await.unwrap();
        svc.catalogs(&CatalogQuery {
            genre: Some("Drama".into()),
            ..CatalogQuery::default()
        })
        .await
        .unwrap();
        {
            let db = svc.database();
            let db = db.lock().unwrap();
            db.set_extension_setting(a.id(), "k", &serde_json::json!(1), 1)
                .unwrap();
        }
        let keys = |svc: &MetadataService| -> Vec<String> {
            let db = svc.database();
            let db = db.lock().unwrap();
            let mut stmt = db
                .connection()
                .prepare("SELECT cache_key FROM cached_metadata ORDER BY cache_key")
                .unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let before = keys(&svc);
        assert!(!before.is_empty());
        for key in &before {
            assert!(key.starts_with("catalog:v2|"), "{key}");
            assert!(!key.contains("fixture|"), "search plaintext in {key}");
            assert!(!key.contains("Drama"), "genre plaintext in {key}");
            assert!(!key.contains("search="), "{key}");
        }
        // The search component is the SHA-256 hex of the query.
        let hashed = sha256_hex(b"fixture");
        assert!(
            before.iter().any(|k| k.contains(&hashed)),
            "hashed query present: {before:?}"
        );

        // Uninstall forgets A completely; B's cache rows survive.
        assert!(svc.uninstall_extension(a.id()).unwrap());
        let after = keys(&svc);
        assert!(
            after.iter().all(|k| !k.contains("dev-fixture-a")),
            "{after:?}"
        );
        assert!(
            after.iter().any(|k| k.contains("dev-fixture-b")),
            "{after:?}"
        );
        let db = svc.database();
        let db = db.lock().unwrap();
        assert!(db.get_extension_setting(a.id(), "k").unwrap().is_none());
    }

    #[test]
    fn expired_cache_purged_at_startup() {
        let db = Database::open_in_memory().unwrap();
        let now = now_secs();
        db.put_cached_metadata("expired", &serde_json::json!(1), now - 100, now - 1)
            .unwrap();
        db.put_cached_metadata("fresh", &serde_json::json!(2), now, now + 10_000)
            .unwrap();
        // Construction runs the startup purge (expired + 64 MiB bound).
        let svc = MetadataService::new(db).unwrap();
        let db = svc.database();
        let db = db.lock().unwrap();
        assert!(db.get_cached_metadata("expired", now).unwrap().is_none());
        assert!(db.get_cached_metadata("fresh", now).unwrap().is_some());
        drop(db);
        assert_eq!(svc.purge_caches().unwrap(), 0, "already purged");
    }

    /// Timing guard (not a benchmark): mapping a large catalog page and
    /// serving catalogs from DB cache must stay far inside UI budgets.
    /// Prints measured numbers under `--nocapture`; bounds are generous
    /// so CI noise cannot flake them.
    #[tokio::test]
    async fn timing_catalog_mapping_and_cache_hit() {
        use lighthouse_addon::MetaPreview;
        let previews: Vec<MetaPreview> = (0..10_000)
            .map(|i| MetaPreview {
                id: format!("tt{i:07}"),
                kind: "movie".into(),
                name: format!("Fixture Film {i}"),
                poster: Some("https://example.invalid/p.jpg".into()),
                poster_shape: None,
                background: None,
                logo: None,
                description: Some("Invented fixture synopsis.".into()),
                release_info: Some("2001".into()),
                imdb_rating: Some("7.1".into()),
                genres: vec!["Drama".into()],
                genre: Vec::new(),
                ..MetaPreview::default()
            })
            .collect();
        let start = Instant::now();
        let mut mapped = 0usize;
        for preview in previews {
            if preview_into_item("org-example-dev-fixture-a", preview).is_ok() {
                mapped += 1;
            }
        }
        let mapping = start.elapsed();
        println!("timing: mapped {mapped} previews in {mapping:?}");
        assert_eq!(mapped, 10_000);
        assert!(
            mapping < Duration::from_secs(2),
            "mapping too slow: {mapping:?}"
        );

        let server = FixtureServer::start().await;
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();
        svc.catalogs(&CatalogQuery::browse()).await.unwrap(); // warm cache
        let start = Instant::now();
        for _ in 0..100 {
            let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
            assert!(page.rows.iter().all(|r| r.from_cache));
        }
        let cache_hits = start.elapsed();
        println!("timing: 100 cache-hit catalogs() calls in {cache_hits:?}");
        assert!(
            cache_hits < Duration::from_secs(5),
            "cache-hit path too slow: {cache_hits:?}"
        );
    }
    #[tokio::test]
    async fn confirmed_local_same_origin_logo_keeps_manifest() {
        // HIGH regression: install validated under ConfirmedLocal but
        // extension_info re-validated as Public, dropping the stored
        // manifest for local addons with same-origin artwork.
        let server = FixtureServer::start().await;
        let logo = server.url("/a/logo.png");
        server.set_route(
            "/local/manifest.json",
            FixtureResponse::json(format!(
                r#"{{"id":"org.example.local","version":"1","name":"Local",
                    "resources":["catalog","meta","stream"],"types":["movie"],
                    "idPrefixes":["tt"],"logo":"{logo}",
                    "catalogs":[{{"type":"movie","id":"top"}}]}}"#
            )),
        );
        server.set_route(
            "/local/catalog/movie/top.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000001","type":"movie","name":"Local Film"}]}"#,
            ),
        );
        let svc = service();
        let info = svc.install_extension(&server.url("/local")).await.unwrap();
        assert!(info.manifest.is_some());
        let listed = svc.list_extensions().unwrap();
        assert!(
            listed[0].manifest.is_some(),
            "stored manifest survives re-read"
        );
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(page.entries().count(), 1);
        assert!(page.rows[0].error.is_none(), "{:?}", page.rows[0].error);

        // Cross-origin LAN artwork is not covered by the local grant.
        server.set_route(
            "/evil/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.evil","version":"1","name":"Evil",
                    "resources":["catalog"],"types":["movie"],
                    "logo":"http://192.168.1.50/logo.png","catalogs":[]}"#,
            ),
        );
        assert!(svc.install_extension(&server.url("/evil")).await.is_err());

        // An old plain-http logo on a public host is never loaded and does
        // not keep the provider out, now or when it is read back.
        server.set_route(
            "/plain/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.plain","version":"1","name":"Plain",
                    "resources":["catalog"],"types":["movie"],
                    "logo":"http://www.example.org/logo.png","catalogs":[]}"#,
            ),
        );
        svc.install_extension(&server.url("/plain")).await.unwrap();
        let listed = svc.list_extensions().unwrap();
        assert!(listed
            .iter()
            .any(|info| info.record.id == "org.example.plain" && info.manifest.is_some()));
    }

    #[tokio::test]
    async fn details_alias_keeps_requested_key_and_kind_mismatch_rejected() {
        // HIGH regression: response-claimed ID re-keyed the library
        // item, orphaning favorites/progress under the requested ID.
        let server = FixtureServer::start().await;
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();
        // Same kind, differing claimed ID: alias, requested key wins.
        server.set_route(
            "/a/meta/movie/tt0000001.json",
            FixtureResponse::json(
                r#"{"meta":{"id":"tmdb:42","type":"movie","name":"Aliased Film"}}"#,
            ),
        );
        let result = svc
            .details_by_id("org.example.dev-fixture-a", MediaKind::Movie, "tt0000001")
            .await
            .unwrap();
        assert_eq!(result.details.item.id.to_string(), "imdb:tt0000001");
        assert!(result.identity.is_aliased());
        assert_eq!(
            result.identity.alias_id().unwrap().to_string(),
            "org-example-dev-fixture-a:tmdb:42"
        );
        {
            let db = svc.database();
            let db = db.lock().unwrap();
            assert!(db
                .get_media_item(&MediaId::imdb("tt0000001").unwrap())
                .unwrap()
                .is_some());
        }
        // Kind mismatch (movie requested, series claimed): rejected,
        // nothing persisted under either ID, not cached.
        server.set_route(
            "/a/meta/movie/tt0000002.json",
            FixtureResponse::json(
                r#"{"meta":{"id":"tt9999999","type":"series","name":"Impostor",
                    "videos":[{"id":"tt9999999:1:1","title":"Pilot","season":1,"episode":1}]}}"#,
            ),
        );
        assert!(svc
            .details_by_id("org.example.dev-fixture-a", MediaKind::Movie, "tt0000002")
            .await
            .is_err());
        let db = svc.database();
        let db = db.lock().unwrap();
        assert!(db
            .get_media_item(&MediaId::imdb("tt0000002").unwrap())
            .unwrap()
            .is_none());
        assert!(db
            .get_media_item(&MediaId::imdb("tt9999999").unwrap())
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn tmdb_shaped_meta_preserves_default_video_and_merges_sparse_refetch() {
        // M-1/M-4/M-5 live shape (Team 11): TMDB-addon meta for
        // `tmdb:603` has no videos; streams key on
        // `behaviorHints.defaultVideoId` (`tt0133093`), runtime is
        // `"2h16min"`, `genre` singular rides with `genres`.
        let server = FixtureServer::start().await;
        server.set_route(
            "/tmdb/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.tmdb-shaped","version":"1","name":"TMDB Shaped Fixture",
                    "resources":["catalog","meta"],"types":["movie","series"],
                    "idPrefixes":["tmdb:"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top"}]}"#,
            ),
        );
        server.set_route(
            "/tmdb/meta/movie/tmdb:603.json",
            FixtureResponse::json(
                r#"{"meta":{"id":"tmdb:603","type":"movie","name":"The Matrix",
                    "poster":"https://example.org/p.jpg",
                    "background":"https://example.org/b.jpg",
                    "description":"A hacker learns the truth.",
                    "releaseInfo":"1999","released":"1999-03-31T00:00:00.000Z",
                    "runtime":"2h16min","imdbRating":"8.7",
                    "genres":["Science Fiction"],"genre":["Action"],
                    "cast":["Keanu Reeves"],
                    "director":["Lana Wachowski","Lilly Wachowski"],
                    "writer":["Lana Wachowski"],
                    "logo":"https://example.org/logo.png",
                    "behaviorHints":{"defaultVideoId":"tt0133093"}}}"#,
            ),
        );
        let svc = service();
        svc.install_extension(&server.url("/tmdb")).await.unwrap();
        let result = svc
            .details_by_id("org.example.tmdb-shaped", MediaKind::Movie, "tmdb:603")
            .await
            .unwrap();
        assert_eq!(result.external_id, "tmdb:603");
        assert_eq!(
            result.details.item.id.to_string(),
            "org-example-tmdb-shaped:tmdb:603"
        );
        // Play target is the declared default video, not meta ID.
        assert_eq!(
            result.playback.default_video_id.as_deref(),
            Some("tt0133093")
        );
        assert_eq!(result.play_target_id(), Some("tt0133093"));
        assert_eq!(result.details.item.genres, ["Science Fiction", "Action"]);
        assert_eq!(result.extras.runtime_secs, Some(8_160));
        assert_eq!(result.extras.cast, ["Keanu Reeves"]);
        assert_eq!(
            result.extras.directors,
            ["Lana Wachowski", "Lilly Wachowski"]
        );
        assert_eq!(
            result.extras.logo_url.as_deref(),
            Some("https://example.org/logo.png")
        );

        // Sparse refetch (name only, no hints/extras/artwork):
        // merged over stale cache + stored row, nothing known is
        // stripped from the result or persistence.
        server.set_route(
            "/tmdb/meta/movie/tmdb:603.json",
            FixtureResponse::json(
                r#"{"meta":{"id":"tmdb:603","type":"movie","name":"The Matrix"}}"#,
            ),
        );
        age_cache_past_freshness(&svc);
        let sparse = svc
            .details_by_id("org.example.tmdb-shaped", MediaKind::Movie, "tmdb:603")
            .await
            .unwrap();
        assert!(!sparse.from_cache, "live sparse refetch");
        assert_eq!(sparse.play_target_id(), Some("tt0133093"));
        assert_eq!(sparse.extras.runtime_secs, Some(8_160));
        assert_eq!(sparse.extras.cast, ["Keanu Reeves"]);
        assert_eq!(
            sparse.details.item.poster_url.as_deref(),
            Some("https://example.org/p.jpg")
        );
        assert_eq!(
            sparse.details.item.description.as_deref(),
            Some("A hacker learns the truth.")
        );
        assert_eq!(sparse.details.item.genres, ["Science Fiction", "Action"]);
        assert_eq!(sparse.details.item.year, Some(1999));
        assert_eq!(sparse.details.item.rating, Some(8.7));
        let db = svc.database();
        let db = db.lock().unwrap();
        let stored = db.get_media_item(&sparse.details.item.id).unwrap().unwrap();
        assert_eq!(
            stored.poster_url.as_deref(),
            Some("https://example.org/p.jpg")
        );
        assert_eq!(stored.genres, ["Science Fiction", "Action"]);
    }

    #[tokio::test]
    async fn invalid_meta_not_cached_and_fixed_addon_recovers() {
        let server = FixtureServer::start().await;
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();
        server.set_route(
            "/a/meta/movie/tt0000001.json",
            FixtureResponse::json(r#"{"meta":{"id":"tt0000001","type":"movie","name":""}}"#),
        );
        assert!(svc
            .details_by_id("org.example.dev-fixture-a", MediaKind::Movie, "tt0000001")
            .await
            .is_err());
        server.set_route(
            "/a/meta/movie/tt0000001.json",
            FixtureResponse::json(
                r#"{"meta":{"id":"tt0000001","type":"movie","name":"Fixed Film"}}"#,
            ),
        );
        let result = svc
            .details_by_id("org.example.dev-fixture-a", MediaKind::Movie, "tt0000001")
            .await
            .unwrap();
        assert_eq!(result.details.item.title, "Fixed Film");
        assert_eq!(
            server.hits("/a/meta/"),
            2,
            "addon re-asked, error not pinned"
        );
    }

    #[tokio::test]
    async fn cache_scoped_to_config_path_and_catalog_dedup_pagination() {
        let server = FixtureServer::start().await;
        let svc = service();
        let manifest = |id: &str| {
            format!(
                r#"{{"id":"{id}","version":"1","name":"Cfg",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{{"type":"movie","id":"top",
                      "extra":[{{"name":"skip"}},{{"name":"genre","options":["Drama"]}}]}}]}}"#
            )
        };
        server.set_route(
            "/configA/manifest.json",
            FixtureResponse::json(manifest("org.example.cfg")),
        );
        server.set_route(
            "/configB/manifest.json",
            FixtureResponse::json(manifest("org.example.cfg")),
        );
        // Config A returns duplicates: row dedups to one entry.
        server.set_route(
            "/configA/catalog/movie/top.json",
            FixtureResponse::json(
                r#"{"metas":[
                    {"id":"tt0000001","type":"movie","name":"A Film"},
                    {"id":"tt0000001","type":"movie","name":"A Film"},
                    {"id":"tt0000001","type":"movie","name":"A Film"}]}"#,
            ),
        );
        server.set_route(
            "/configB/catalog/movie/top.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000002","type":"movie","name":"B Film"}]}"#,
            ),
        );
        svc.install_extension(&server.url("/configA"))
            .await
            .unwrap();
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(page.entries().count(), 1, "duplicates deduped in row");
        assert_eq!(page.rows[0].next_skip, Some(3), "offset by raw count");
        assert_eq!(
            page.rows[0].extra_options("genre"),
            Some(&["Drama".to_owned()][..])
        );
        assert!(CatalogQuery::browse().next_page(&page.rows[0]).is_some());

        // Same id+origin, different config path: must not serve A's cache.
        svc.install_extension(&server.url("/configB"))
            .await
            .unwrap();
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(page.entries().next().unwrap().item.title, "B Film");
        assert!(!page.rows[0].from_cache);
        assert_eq!(server.hits("/configB/catalog"), 1);
        // Cache keys carry no raw config path.
        let db = svc.database();
        let db = db.lock().unwrap();
        let mut stmt = db
            .connection()
            .prepare("SELECT cache_key FROM cached_metadata")
            .unwrap();
        let keys: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            keys.iter()
                .all(|k| !k.contains("configA") && !k.contains("configB")),
            "{keys:?}"
        );
    }

    #[test]
    fn absurd_config_is_clamped_not_panicking() {
        let svc = MetadataService::with_config(
            Database::open_in_memory().unwrap(),
            MetadataServiceConfig {
                catalog_ttl: Duration::from_secs(u64::MAX / 2),
                meta_ttl: Duration::MAX,
                max_concurrency: usize::MAX,
                stream_timeout: Duration::MAX,
                catalog_timeout: Duration::MAX,
                max_catalog_jobs: usize::MAX,
                ..MetadataServiceConfig::default()
            },
        )
        .unwrap();
        let config = svc.config();
        assert_eq!(config.max_concurrency, MAX_SERVICE_CONCURRENCY);
        assert_eq!(config.catalog_ttl, MAX_SERVICE_TTL);
        assert_eq!(config.meta_ttl, MAX_SERVICE_TTL);
        assert_eq!(config.stream_timeout, MAX_STREAM_TIMEOUT);
        assert_eq!(config.catalog_timeout, MAX_CATALOG_TIMEOUT);
        assert_eq!(config.max_catalog_jobs, MAX_CATALOG_JOBS);
        // Zero planned jobs clamps up to one, never a dead screen.
        assert_eq!(
            MetadataServiceConfig {
                max_catalog_jobs: 0,
                ..MetadataServiceConfig::default()
            }
            .sanitized()
            .max_catalog_jobs,
            1
        );
        // Expiry arithmetic saturates instead of overflowing.
        assert_eq!(expiry(i64::MAX - 1, i64::MAX), i64::MAX);
        assert_eq!(
            effective_ttl(Duration::MAX, Some(u64::MAX)),
            MAX_SERVICE_TTL.as_secs() as i64
        );
    }

    #[tokio::test]
    async fn catalog_planned_jobs_cap_reports_summary_row() {
        // F-AGG1: A plans 2 browse catalogs, broken a third; with a
        // cap of 2 the third is never queried and is reported as
        // one summary error row, planned rows unaffected.
        let server = FixtureServer::start().await;
        let svc = MetadataService::with_config(
            Database::open_in_memory().unwrap(),
            MetadataServiceConfig {
                max_catalog_jobs: 2,
                ..MetadataServiceConfig::default()
            },
        )
        .unwrap();
        install_a_and_broken(&server, &svc).await;

        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(page.rows.len(), 3);
        assert_eq!(page.rows[0].catalog_id, "top");
        assert!(!page.rows[0].entries.is_empty());
        assert_eq!(page.rows[1].catalog_kind, "series");
        let summary = &page.rows[2];
        assert_eq!(summary.addon_id, "org.example.dev-fixture-broken");
        assert!(summary.entries.is_empty());
        let error = summary.error.as_deref().unwrap();
        assert!(error.contains("1 catalog(s) not queried"), "{error}");
        assert!(error.contains("cap of 2 planned jobs"), "{error}");
        assert_eq!(server.hits("/broken/catalog/"), 0, "over-cap never fetched");
    }

    /// Team 21 §1b: a targeted query plans exactly one catalog —
    /// sibling catalogs and other extensions are never fetched —
    /// and `next_page` carries the target so load-more tickets
    /// are single-job fetches.
    #[tokio::test]
    async fn targeted_catalog_query_hits_only_the_target() {
        let server = FixtureServer::start().await;
        let svc = service();
        install_a_and_broken(&server, &svc).await;

        let key = CatalogKey {
            addon_id: "org.example.dev-fixture-a".into(),
            catalog_kind: "series".into(),
            catalog_id: "top".into(),
        };
        let report = svc
            .catalogs_report(&CatalogQuery::browse().only_catalog(key.clone()))
            .await
            .unwrap();
        assert_eq!(report.page.rows.len(), 1, "{:?}", report.page.rows);
        assert_eq!(report.freshness.len(), 1);
        let row = &report.page.rows[0];
        assert_eq!(row.addon_id, key.addon_id);
        assert_eq!(row.catalog_kind, "series");
        assert!(!row.entries.is_empty());
        assert_eq!(server.hits("/a/catalog/series/top.json"), 1);
        assert_eq!(server.hits("/a/catalog/movie/"), 0, "sibling not fetched");
        assert_eq!(
            server.hits("/broken/catalog/"),
            0,
            "other addon not fetched"
        );

        // next_page targets the row's own catalog at its offset.
        let next = CatalogQuery::browse()
            .next_page(row)
            .expect("series top declares skip and returned entries");
        assert_eq!(next.only, Some(key));
        assert_eq!(next.skip, row.next_skip.unwrap());

        // A vanished target (unknown addon) yields no row at all,
        // not a fan-out and not an error summary.
        let gone = svc
            .catalogs(&CatalogQuery::browse().only_catalog(CatalogKey {
                addon_id: "org.example.gone".into(),
                catalog_kind: "movie".into(),
                catalog_id: "top".into(),
            }))
            .await
            .unwrap();
        assert!(gone.rows.is_empty(), "{gone:?}");
    }

    /// Team 21 §1b: filtering happens before the jobs cap, so
    /// with a cap of 1 a targeted fetch of the *second* planned
    /// catalog still runs, and the over-cap summary never counts
    /// non-target catalogs.
    #[tokio::test]
    async fn targeted_catalog_query_ignores_non_targets_for_the_cap() {
        let server = FixtureServer::start().await;
        let svc = MetadataService::with_config(
            Database::open_in_memory().unwrap(),
            MetadataServiceConfig {
                max_catalog_jobs: 1,
                ..MetadataServiceConfig::default()
            },
        )
        .unwrap();
        install_a_and_broken(&server, &svc).await;

        let page = svc
            .catalogs(&CatalogQuery::browse().only_catalog(CatalogKey {
                addon_id: "org.example.dev-fixture-a".into(),
                catalog_kind: "series".into(),
                catalog_id: "top".into(),
            }))
            .await
            .unwrap();
        assert_eq!(page.rows.len(), 1, "no summary row: {page:?}");
        assert!(page.rows[0].error.is_none(), "{:?}", page.rows[0]);
        assert!(!page.rows[0].entries.is_empty());
        assert_eq!(server.hits("/a/catalog/movie/"), 0);
        assert_eq!(server.hits("/broken/catalog/"), 0);
    }

    #[test]
    fn fair_spawn_ranks_interleave_addons_and_deprioritize_probes() {
        // Live shape (2026-12-28): a slow addon with many
        // catalogs planned first must not take every permit
        // before a fast addon's first catalog spawns.
        let jobs = [
            ("slow", false),
            ("slow", false),
            ("slow", false),
            ("slow", false),
            ("fast", false),
            ("fast", false),
            ("degraded", true),
        ];
        let ranks = fair_spawn_ranks(&jobs);
        let mut spawn_order: Vec<usize> = (0..jobs.len()).collect();
        spawn_order.sort_by_key(|&i| ranks[i]);
        // First round: slow#0, fast#0; then slow#1, fast#1;
        // slow's remaining catalogs; the probe last. Plan order
        // within each addon is preserved.
        assert_eq!(spawn_order, [0, 4, 1, 5, 2, 3, 6]);
        assert_eq!(fair_spawn_ranks(&[]), Vec::<usize>::new());
        assert_eq!(fair_spawn_ranks(&[("only", false)]), [0]);
    }

    #[tokio::test]
    async fn catalog_deadline_covers_queue_and_preserves_cached_rows() {
        // F-AGG1: hold the only semaphore permit so the uncached
        // (broken) catalog starves in the queue; the total deadline
        // must cut it off as an error row while cache-served rows
        // paint normally — partial results, bounded latency.
        let server = FixtureServer::start().await;
        let svc = MetadataService::with_config(
            Database::open_in_memory().unwrap(),
            MetadataServiceConfig {
                max_concurrency: 1,
                catalog_timeout: Duration::from_millis(300),
                ..MetadataServiceConfig::default()
            },
        )
        .unwrap();
        install_a_and_broken(&server, &svc).await;
        // Prime A's cache; broken 500s and is never cached.
        let primed = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(primed.rows.len(), 3);
        assert!(primed.rows[2].error.is_some());

        let _permit = svc.inner.semaphore.acquire().await.unwrap();
        let started = Instant::now();
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "deadline held the screen: {elapsed:?}"
        );
        assert_eq!(page.rows.len(), 3);
        assert!(page.rows[0].from_cache && !page.rows[0].entries.is_empty());
        assert!(page.rows[1].from_cache && !page.rows[1].entries.is_empty());
        let error = page.rows[2].error.as_deref().unwrap();
        assert!(error.contains("no response within 300ms"), "{error}");
    }

    #[tokio::test]
    async fn details_cache_hit_skips_persistence_when_unchanged() {
        // F-DB2: a cache-hit details() whose stored rows already
        // match must not rewrite them (sentinel `updated_at`
        // survives); if a stored row diverges, the full upsert
        // runs and restores it.
        let server = FixtureServer::start().await;
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();
        let first = svc
            .details_by_id("org.example.dev-fixture-a", MediaKind::Series, "tt0000010")
            .await
            .unwrap();
        assert!(!first.from_cache);
        let item_id = first.details.item.id.clone();
        let updated_at = |svc: &MetadataService| -> i64 {
            let db = svc.database();
            let db = db.lock().unwrap();
            db.connection()
                .query_row(
                    "SELECT updated_at FROM media_items \
                     WHERE provider = ?1 AND external_id = ?2",
                    (&item_id.provider, &item_id.external_id),
                    |row| row.get(0),
                )
                .unwrap()
        };
        {
            let db = svc.database();
            let db = db.lock().unwrap();
            db.connection()
                .execute("UPDATE media_items SET updated_at = 42", [])
                .unwrap();
        }
        let second = svc
            .details_by_id("org.example.dev-fixture-a", MediaKind::Series, "tt0000010")
            .await
            .unwrap();
        assert!(second.from_cache);
        assert_eq!(updated_at(&svc), 42, "unchanged cache hit rewrote rows");

        // Diverge a stored episode: next cache hit must re-persist.
        {
            let db = svc.database();
            let db = db.lock().unwrap();
            db.connection()
                .execute("UPDATE episodes SET title = 'Tampered'", [])
                .unwrap();
        }
        let third = svc
            .details_by_id("org.example.dev-fixture-a", MediaKind::Series, "tt0000010")
            .await
            .unwrap();
        assert!(third.from_cache);
        // Diff-bounded: the diverged episode is restored below,
        // but the unchanged item row is not rewritten.
        assert_eq!(updated_at(&svc), 42, "unchanged item row was rewritten");
        let db = svc.database();
        let db = db.lock().unwrap();
        let episodes = db.list_episodes(&item_id).unwrap();
        assert!(
            episodes.iter().all(|e| e.title != "Tampered"),
            "{episodes:?}"
        );
    }

    /// Age every cached catalog/meta envelope past freshness while
    /// keeping its DB hard expiry in the future (the stale window).
    fn age_cache_past_freshness(svc: &MetadataService) {
        let db = svc.database();
        let db = db.lock().unwrap();
        let keys: Vec<String> = {
            let mut stmt = db
                .connection()
                .prepare("SELECT cache_key FROM cached_metadata")
                .unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        for key in keys {
            let payload = db.get_cached_metadata(&key, now_secs()).unwrap().unwrap();
            let (inner, _) = unwrap_cached_payload(payload, now_secs());
            db.put_cached_metadata(
                &key,
                &wrap_cached_payload(&inner, now_secs() - 60),
                now_secs() - 3600,
                now_secs() + STALE_SERVE_WINDOW_SECS,
            )
            .unwrap();
        }
    }

    #[tokio::test]
    async fn stale_catalog_served_when_refetch_fails_then_live_recovers() {
        let server = FixtureServer::start().await;
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();
        let primed = svc.catalogs_report(&CatalogQuery::browse()).await.unwrap();
        assert!(primed.freshness.iter().all(|f| *f == CacheFreshness::Live));
        assert!(!primed.page.rows[0].entries.is_empty());

        // Fresh cache: no network, labelled fresh.
        let hits = server.hits("/a/catalog/");
        let fresh = svc.catalogs_report(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(server.hits("/a/catalog/"), hits);
        assert!(fresh
            .freshness
            .iter()
            .all(|f| *f == CacheFreshness::FreshCache));

        // Past freshness + addon now failing: stale rows served,
        // labelled stale, not error rows (offline != empty Home).
        age_cache_past_freshness(&svc);
        server.set_route("/a/catalog/movie/top.json", FixtureResponse::status(500));
        server.set_route("/a/catalog/series/top.json", FixtureResponse::status(500));
        let stale = svc.catalogs_report(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(stale.page.rows.len(), 2);
        for (row, freshness) in stale.page.rows.iter().zip(&stale.freshness) {
            assert!(row.error.is_none(), "{row:?}");
            assert!(row.from_cache);
            assert!(!row.entries.is_empty());
            assert!(freshness.is_stale(), "{freshness:?}");
        }

        // Addon recovers: live data wins over stale.
        server.set_route(
            "/a/catalog/movie/top.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000001","type":"movie","name":"Fixture Film One"}]}"#,
            ),
        );
        let recovered = svc.catalogs_report(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(recovered.freshness[0], CacheFreshness::Live);
        assert!(!recovered.page.rows[0].from_cache);
    }

    #[tokio::test]
    async fn stale_details_served_on_failure_but_not_on_404() {
        let server = FixtureServer::start().await;
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        let entry = page
            .entries()
            .find(|e| e.external_id == "tt0000010")
            .unwrap()
            .clone();
        svc.details(&entry).await.unwrap();

        age_cache_past_freshness(&svc);
        server.set_route(
            "/a/meta/series/tt0000010.json",
            FixtureResponse::status(500),
        );
        let stale = svc.details_report(&entry).await.unwrap();
        assert!(stale.freshness.is_stale(), "{:?}", stale.freshness);
        assert!(stale.result.from_cache);
        assert_eq!(stale.result.details.episodes.len(), 3);

        // 404 is definitive: no stale resurrection.
        server.set_route(
            "/a/meta/series/tt0000010.json",
            FixtureResponse::status(404),
        );
        let err = svc.details(&entry).await.unwrap_err();
        assert!(matches!(err, ServiceError::NotFound(_)), "{err:?}");
    }

    /// Saved titles are found without a request, by the start of any word.
    #[tokio::test]
    async fn search_saved_finds_saved_titles_and_asks_nobody() {
        let server = FixtureServer::start().await;
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();
        let profile = Profile::new("Fixture");
        svc.lock_db().unwrap().create_profile(&profile, 1).unwrap();
        svc.catalogs_report(&CatalogQuery::browse()).await.unwrap();
        let before = server.request_paths().len();
        let found = svc.search_saved(&profile, "film fix").await.unwrap();
        assert!(!found.entries.is_empty());
        assert!(found
            .entries
            .iter()
            .all(|entry| title_has_words(&entry.item.title, "film fix")));
        let nothing = svc.search_saved(&profile, "ixture").await.unwrap();
        assert!(nothing.entries.is_empty());
        assert_eq!(server.request_paths().len(), before);
    }

    /// A catalog that failed is left alone until the back-off ends or the
    /// viewer asks again.
    #[tokio::test]
    async fn failed_catalogs_are_not_asked_again_at_once() {
        let server = FixtureServer::start().await;
        let config = MetadataServiceConfig {
            failure_backoff: Duration::from_secs(600),
            ..MetadataServiceConfig::default()
        };
        let svc =
            MetadataService::with_config(Database::open_in_memory().unwrap(), config).unwrap();
        svc.install_extension(&server.url("/broken")).await.unwrap();
        let asked = || server.hits("/broken/catalog/");
        svc.catalogs_report(&CatalogQuery::browse()).await.unwrap();
        let first = asked();
        assert!(first > 0);
        let again = svc.catalogs_report(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(asked(), first);
        assert!(again.page.rows.iter().all(|row| row.error.is_some()));
        svc.retry_failed_catalogs();
        svc.catalogs_report(&CatalogQuery::browse()).await.unwrap();
        assert!(asked() > first);
    }

    #[tokio::test]
    async fn search_with_library_merges_favorites_and_provenance() {
        let server = FixtureServer::start().await;
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();
        svc.install_extension(&server.url("/b")).await.unwrap();
        let profile = Profile::new("Alex");
        {
            let db = svc.lock_db().unwrap();
            db.create_profile(&profile, 1).unwrap();
            // Library copy of a title both addons also return, plus
            // a library-only match and a non-matching favorite.
            for (imdb, title) in [
                ("tt0000001", "Fixture Film One"),
                ("tt0000999", "Fixture Library Only"),
                ("tt0000888", "Unrelated Favorite"),
            ] {
                let item = MediaItem::new(MediaId::imdb(imdb).unwrap(), MediaKind::Movie, title);
                db.upsert_media_item(&item, 1).unwrap();
                db.add_favorite(profile.id, &item.id, 1).unwrap();
            }
        }
        let merged = svc
            .search_with_library(&profile, "fixture", None)
            .await
            .unwrap();
        let ids: Vec<String> = merged
            .entries
            .iter()
            .map(|e| e.item.id.to_string())
            .collect();
        assert!(!ids.contains(&"imdb:tt0000888".to_owned()), "{ids:?}");
        let shared = merged
            .entries
            .iter()
            .find(|e| e.item.id.to_string() == "imdb:tt0000001")
            .unwrap();
        assert!(shared.in_library);
        assert!(shared.catalog_entry.is_some());
        // Library + addon A + addon B provenance all retained.
        assert_eq!(shared.provenance.len(), 3, "{:?}", shared.provenance);
        let library_only = merged
            .entries
            .iter()
            .find(|e| e.item.id.to_string() == "imdb:tt0000999")
            .unwrap();
        assert!(library_only.in_library);
        assert!(library_only.catalog_entry.is_none());
        // In-library results rank ahead of addon-only same-tier ones.
        let first_addon_only = merged.entries.iter().position(|e| !e.in_library).unwrap();
        assert!(merged.entries[..first_addon_only]
            .iter()
            .all(|e| e.in_library));
    }

    /// CS-4: per-extension error rows (no stored manifest here) count
    /// against `max_catalog_jobs`; retained rows stay bounded however
    /// many broken extensions are installed, excess folded into the
    /// one summary row.
    #[tokio::test]
    async fn error_rows_count_against_catalog_jobs_cap() {
        let svc = MetadataService::with_config(
            Database::open_in_memory().unwrap(),
            MetadataServiceConfig {
                max_catalog_jobs: 8,
                ..MetadataServiceConfig::default()
            },
        )
        .unwrap();
        {
            let db = svc.database();
            let db = db.lock().unwrap();
            for i in 0..300 {
                db.install_extension(&InstalledExtension {
                    id: format!("org.example.broken-{i}"),
                    name: format!("Broken {i}"),
                    version: "0.1.0".into(),
                    manifest_url: None,
                    transport_url: None,
                    manifest_json: None,
                    enabled: true,
                    installed_at: i64::from(i),
                    updated_at: 1,
                })
                .unwrap();
            }
        }
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(page.rows.len(), 9, "8 error rows + summary: {page:?}");
        assert!(page.rows[..8].iter().all(|row| row
            .error
            .as_deref()
            .is_some_and(|e| e.contains("no stored manifest"))));
        let summary = page.rows[8].error.as_deref().unwrap();
        assert!(summary.contains("292"), "{summary}");
        assert!(summary.contains("cap of 8 planned jobs"), "{summary}");
    }

    /// CS-5: a non-empty refetch whose every item is unmappable is a
    /// broken addon, not an empty live catalog: the stale copy is
    /// served (labelled stale), and with no stale copy the row is an
    /// error, never a blank "Live" row.
    #[tokio::test]
    async fn all_unmappable_refetch_serves_stale_or_errors() {
        let server = FixtureServer::start().await;
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();
        let primed = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert!(primed.rows.iter().all(|row| !row.entries.is_empty()));

        age_cache_past_freshness(&svc);
        let broken = r#"{"metas":[{"id":"","type":"book","name":""}]}"#;
        server.set_route("/a/catalog/movie/top.json", FixtureResponse::json(broken));
        server.set_route("/a/catalog/series/top.json", FixtureResponse::json(broken));
        let stale = svc.catalogs_report(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(stale.page.rows.len(), 2);
        for (row, freshness) in stale.page.rows.iter().zip(&stale.freshness) {
            assert!(row.error.is_none(), "{row:?}");
            assert!(row.from_cache, "{row:?}");
            assert!(!row.entries.is_empty(), "stale entries served: {row:?}");
            assert!(freshness.is_stale(), "{freshness:?}");
        }

        // No stale copy: an error row, not a blank live row.
        let fresh_svc = service();
        fresh_svc
            .install_extension(&server.url("/a"))
            .await
            .unwrap();
        let report = fresh_svc
            .catalogs_report(&CatalogQuery::browse())
            .await
            .unwrap();
        assert_eq!(report.page.rows.len(), 2);
        for (row, freshness) in report.page.rows.iter().zip(&report.freshness) {
            assert!(row.entries.is_empty(), "{row:?}");
            let error = row.error.as_deref().unwrap();
            assert!(error.contains("unmappable"), "{error}");
            assert_eq!(*freshness, CacheFreshness::NotServed);
        }
    }

    /// CS-7: `skip` a catalog does not declare is never sent, so the
    /// row must report the offset actually fetched (0) and every
    /// requested offset must share the one cache entry — no refetch
    /// of the identical URL under a fragmented key.
    #[tokio::test]
    async fn unsupported_skip_reports_zero_and_shares_cache() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/noskip/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.noskip","version":"1.0.0","name":"No Skip",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top"}]}"#,
            ),
        );
        server.set_route(
            "/noskip/catalog/movie/top.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000001","type":"movie","name":"Only Page"}]}"#,
            ),
        );
        let svc = service();
        svc.install_extension(&server.url("/noskip")).await.unwrap();

        let page = svc
            .catalogs(&CatalogQuery::browse().with_skip(100))
            .await
            .unwrap();
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].skip, 0, "fetched page 0: {:?}", page.rows[0]);
        assert_eq!(page.rows[0].next_skip, None);
        assert_eq!(page.rows[0].entries.len(), 1);
        assert_eq!(server.hits("/noskip/catalog/"), 1);

        let page = svc
            .catalogs(&CatalogQuery::browse().with_skip(200))
            .await
            .unwrap();
        assert_eq!(page.rows[0].skip, 0);
        assert!(
            page.rows[0].from_cache,
            "same cache entry: {:?}",
            page.rows[0]
        );
        assert_eq!(server.hits("/noskip/catalog/"), 1, "no identical refetch");
    }

    /// C-1 backend: load-more pagination. `skip` is forwarded to the
    /// addon, pages merge with cross-page dedup (first wins, order
    /// preserved), `has_more` stays a candidate while new entries
    /// arrive, and an all-duplicate page (skip-ignoring addon, C-9)
    /// terminates pagination instead of looping forever. The addon
    /// protocol carries no total, so `total()` is `None` until a
    /// terminal page proves the accumulated row complete.
    #[tokio::test]
    async fn catalog_pagination_merges_pages_with_dedup_and_terminates() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/paged/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.paged","version":"1.0.0","name":"Paged",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top",
                      "extra":[{"name":"skip"}]}]}"#,
            ),
        );
        let metas = |ids: &[&str]| {
            let items: Vec<String> = ids
                .iter()
                .map(|id| format!(r#"{{"id":"{id}","type":"movie","name":"Film {id}"}}"#))
                .collect();
            FixtureResponse::json(format!(r#"{{"metas":[{}]}}"#, items.join(",")))
        };
        server.set_route(
            "/paged/catalog/movie/top.json",
            metas(&["tt0000001", "tt0000002"]),
        );
        // Overlapping page: tt0000002 repeats, tt0000003 is new.
        server.set_route(
            "/paged/catalog/movie/top/skip=2.json",
            metas(&["tt0000002", "tt0000003"]),
        );
        // Skip-ignoring tail: only duplicates, raw non-empty.
        server.set_route(
            "/paged/catalog/movie/top/skip=4.json",
            metas(&["tt0000003"]),
        );
        let svc = service();
        svc.install_extension(&server.url("/paged")).await.unwrap();

        let query = CatalogQuery::browse();
        let mut page = svc.catalogs(&query).await.unwrap();
        assert_eq!(page.rows.len(), 1);
        assert!(page.has_more());
        assert_eq!(page.rows[0].total(), None, "no total in protocol");
        assert_eq!(page.total(), None);

        let next_query = query.next_page(&page.rows[0]).expect("candidate page");
        assert_eq!(next_query.skip, 2);
        let page2 = svc.catalogs(&next_query).await.unwrap();
        assert!(
            server
                .request_paths()
                .iter()
                .any(|p| p == "/paged/catalog/movie/top/skip=2.json"),
            "skip forwarded: {:?}",
            server.request_paths()
        );
        assert_eq!(page.merge_next_page(page2), 1, "only tt0000003 is new");
        let ids: Vec<&str> = page.rows[0]
            .entries
            .iter()
            .map(|e| e.external_id.as_str())
            .collect();
        assert_eq!(ids, ["tt0000001", "tt0000002", "tt0000003"]);
        assert!(page.rows[0].has_more(), "new entries: keep paging");
        assert_eq!(page.rows[0].next_skip, Some(4));
        assert_eq!(page.rows[0].total(), None);

        let page3 = svc
            .catalogs(&query.next_page(&page.rows[0]).unwrap())
            .await
            .unwrap();
        assert!(server
            .request_paths()
            .iter()
            .any(|p| p == "/paged/catalog/movie/top/skip=4.json"));
        assert_eq!(page.merge_next_page(page3), 0, "all duplicates");
        assert!(!page.has_more(), "duplicate page terminates (C-9)");
        assert_eq!(page.rows[0].next_skip, None);
        assert_eq!(page.rows[0].entries.len(), 3);
        assert_eq!(page.rows[0].total(), Some(3));
        assert_eq!(page.total(), Some(3));
        assert!(query.next_page(&page.rows[0]).is_none());
    }

    /// C-1 backend: a failed next page must not destroy accumulated
    /// entries or consume the offset — the same `next_skip` stays
    /// available for retry. A row from another catalog never merges.
    #[tokio::test]
    async fn catalog_pagination_error_page_preserves_entries_and_offset() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/paged/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.paged","version":"1.0.0","name":"Paged",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Top",
                      "extra":[{"name":"skip"}]}]}"#,
            ),
        );
        server.set_route(
            "/paged/catalog/movie/top.json",
            FixtureResponse::json(r#"{"metas":[{"id":"tt0000001","type":"movie","name":"One"}]}"#),
        );
        server.set_route(
            "/paged/catalog/movie/top/skip=1.json",
            FixtureResponse::status(500),
        );
        let svc = service();
        svc.install_extension(&server.url("/paged")).await.unwrap();

        let query = CatalogQuery::browse();
        let mut page = svc.catalogs(&query).await.unwrap();
        let failed = svc
            .catalogs(&query.next_page(&page.rows[0]).unwrap())
            .await
            .unwrap();
        assert!(failed.rows[0].error.is_some(), "{:?}", failed.rows[0]);
        assert_eq!(page.merge_next_page(failed), 0);
        assert_eq!(page.rows[0].entries.len(), 1, "entries preserved");
        assert!(page.rows[0].error.is_none(), "row stays usable");
        assert_eq!(page.rows[0].next_skip, Some(1), "offset retryable");
        assert!(page.rows[0].has_more());
        assert_eq!(page.rows[0].total(), None);
    }

    /// CS-6: merged/deduped search tier and display come from the
    /// best-matching copy of a title — an exact library match is not
    /// demoted by an addon alias copy, and a later addon's exact copy
    /// beats an earlier addon's alias in plain search too.
    #[tokio::test]
    async fn search_tier_uses_best_matching_copy() {
        let server = FixtureServer::start().await;
        let search_manifest = |id: &str| {
            format!(
                r#"{{"id":"{id}","version":"1.0.0","name":"{id}",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{{"type":"movie","id":"search","name":"Search",
                      "extra":[{{"name":"search","isRequired":true}}]}}]}}"#
            )
        };
        // Addon one knows tt0000001 only under an alias title.
        server.set_route(
            "/alias/manifest.json",
            FixtureResponse::json(search_manifest("org.example.alias")),
        );
        server.set_route(
            "/alias/catalog/movie/search/search=matrix.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000001","type":"movie","name":"Speed"}]}"#,
            ),
        );
        // Addon two returns the exact title plus a weaker match.
        server.set_route(
            "/exact/manifest.json",
            FixtureResponse::json(search_manifest("org.example.exact")),
        );
        server.set_route(
            "/exact/catalog/movie/search/search=matrix.json",
            FixtureResponse::json(
                r#"{"metas":[
                  {"id":"tt0000001","type":"movie","name":"Matrix"},
                  {"id":"tt0000002","type":"movie","name":"Matrix Reloaded"}]}"#,
            ),
        );

        // Plain search: first copy is the alias, best copy wins.
        let svc = service();
        svc.install_extension(&server.url("/alias")).await.unwrap();
        svc.install_extension(&server.url("/exact")).await.unwrap();
        let results = svc.search("matrix", None).await.unwrap();
        let titles: Vec<&str> = results
            .entries
            .iter()
            .map(|e| e.item.title.as_str())
            .collect();
        assert_eq!(titles, ["Matrix", "Matrix Reloaded"], "{results:?}");

        // Library merge: exact library copy + alias addon copy only,
        // against a weaker addon-only match.
        server.set_route(
            "/weaker/manifest.json",
            FixtureResponse::json(search_manifest("org.example.weaker")),
        );
        server.set_route(
            "/weaker/catalog/movie/search/search=matrix.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000002","type":"movie","name":"Matrix Reloaded"}]}"#,
            ),
        );
        let svc = service();
        svc.install_extension(&server.url("/alias")).await.unwrap();
        svc.install_extension(&server.url("/weaker")).await.unwrap();
        let profile = Profile::new("Alex");
        {
            let db = svc.lock_db().unwrap();
            db.create_profile(&profile, 1).unwrap();
            let item = MediaItem::new(
                MediaId::imdb("tt0000001").unwrap(),
                MediaKind::Movie,
                "Matrix",
            );
            db.upsert_media_item(&item, 1).unwrap();
            db.add_favorite(profile.id, &item.id, 1).unwrap();
        }
        let merged = svc
            .search_with_library(&profile, "matrix", None)
            .await
            .unwrap();
        let titles: Vec<&str> = merged
            .entries
            .iter()
            .map(|e| e.item.title.as_str())
            .collect();
        assert_eq!(titles, ["Matrix", "Matrix Reloaded"], "{merged:?}");
        let exact = &merged.entries[0];
        assert!(exact.in_library);
        assert_eq!(
            exact.title_match,
            crate::discovery::TitleMatch::Exact,
            "{exact:?}"
        );
        assert!(exact.catalog_entry.is_some(), "details route retained");
        assert_eq!(exact.provenance.len(), 2, "{:?}", exact.provenance);
    }

    /// S-3/S-4 wiring: `search_with_library` feeds `catalogs_report`
    /// rows (with freshness) into `merge_search_rows`, so the result
    /// carries the exact outcome/counts, attributed failures, and
    /// per-source freshness — including stale labelling when the
    /// refetch fails — instead of the legacy flattened merge's
    /// `Unknown` outcome and freshness-free provenance.
    #[tokio::test]
    async fn search_with_library_reports_outcome_failures_and_freshness() {
        use crate::discovery::{MetadataSource, SearchOutcome};

        let server = FixtureServer::start().await;
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();
        svc.install_extension(&server.url("/b")).await.unwrap();
        svc.install_extension(&server.url("/broken")).await.unwrap();
        let profile = Profile::new("Alex");
        {
            let db = svc.lock_db().unwrap();
            db.create_profile(&profile, 1).unwrap();
            let item = MediaItem::new(
                MediaId::imdb("tt0000001").unwrap(),
                MediaKind::Movie,
                "Fixture Film One",
            );
            db.upsert_media_item(&item, 1).unwrap();
            db.add_favorite(profile.id, &item.id, 1).unwrap();
        }

        // A movie + A series + B movie answer live; broken 500s.
        let merged = svc
            .search_with_library(&profile, "fixture", None)
            .await
            .unwrap();
        assert_eq!(merged.outcome, SearchOutcome::Partial, "{merged:?}");
        assert!(merged.is_partial());
        assert_eq!(merged.queried_catalogs, Some(4), "{merged:?}");
        assert_eq!(merged.succeeded_catalogs, Some(3), "{merged:?}");
        assert_eq!(merged.failed_catalogs, 1, "{merged:?}");
        assert!(merged.addon_answered());
        assert!(merged.retryable(), "a 500 is retryable: {merged:?}");
        assert!(!merged.has_stale_results(), "{merged:?}");
        assert_eq!(merged.failures.len(), 1, "{merged:?}");
        assert_eq!(
            merged.failures[0].addon_id,
            "org.example.dev-fixture-broken"
        );
        assert!(merged.failures[0].retryable);
        assert_eq!(merged.failures[0].freshness, CacheFreshness::NotServed);
        assert_eq!(merged.errors.len(), 1, "{merged:?}");
        let shared = merged
            .entries
            .iter()
            .find(|e| e.item.id.to_string() == "imdb:tt0000001")
            .unwrap();
        assert!(shared.in_library);
        assert_eq!(shared.provenance.len(), 3, "{:?}", shared.provenance);
        for provenance in &shared.provenance {
            match &provenance.source {
                MetadataSource::LocalLibrary => {
                    assert_eq!(provenance.freshness, None, "{provenance:?}");
                }
                MetadataSource::Addon { .. } => {
                    assert_eq!(
                        provenance.freshness,
                        Some(CacheFreshness::Live),
                        "{provenance:?}"
                    );
                }
            }
        }

        // Past freshness with every answering addon now failing: the
        // saved copies are served stale (still Partial, broken still
        // failing) and labelled stale through the merge.
        age_cache_past_freshness(&svc);
        for path in [
            "/a/catalog/movie/search/search=fixture.json",
            "/a/catalog/series/search/search=fixture.json",
            "/b/catalog/movie/search/search=fixture.json",
        ] {
            server.set_route(path, FixtureResponse::status(500));
        }
        let stale = svc
            .search_with_library(&profile, "fixture", None)
            .await
            .unwrap();
        assert_eq!(stale.outcome, SearchOutcome::Partial, "{stale:?}");
        assert_eq!(stale.queried_catalogs, Some(4), "{stale:?}");
        assert_eq!(stale.succeeded_catalogs, Some(3), "{stale:?}");
        assert_eq!(stale.failed_catalogs, 1, "{stale:?}");
        assert!(stale.has_stale_results(), "{stale:?}");
        let shared = stale
            .entries
            .iter()
            .find(|e| e.item.id.to_string() == "imdb:tt0000001")
            .unwrap();
        assert!(shared.is_stale(), "{shared:?}");
        assert!(
            shared
                .provenance
                .iter()
                .filter(|p| matches!(p.source, MetadataSource::Addon { .. }))
                .all(|p| p.freshness.is_some_and(CacheFreshness::is_stale)),
            "{:?}",
            shared.provenance
        );
    }

    /// Plain-search report variant: same fan-out/dedup/ranking as
    /// `search`, but the merged report shape — exact outcome/counts,
    /// attributed failures, per-source freshness — with no library
    /// candidates mixed in. Blank query stays the default
    /// (`Unknown`) result; no searchable catalogs is its own
    /// outcome, never a zero-hit search.
    #[tokio::test]
    async fn search_report_outcome_freshness_and_plain_search_parity() {
        use crate::discovery::SearchOutcome;

        let server = FixtureServer::start().await;
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();
        svc.install_extension(&server.url("/b")).await.unwrap();
        svc.install_extension(&server.url("/broken")).await.unwrap();

        let report = svc.search_report("fixture", None).await.unwrap();
        assert_eq!(report.outcome, SearchOutcome::Partial, "{report:?}");
        assert_eq!(report.queried_catalogs, Some(4), "{report:?}");
        assert_eq!(report.succeeded_catalogs, Some(3), "{report:?}");
        assert_eq!(report.failed_catalogs, 1, "{report:?}");
        assert!(report.retryable(), "{report:?}");
        assert_eq!(report.failures.len(), 1, "{report:?}");
        assert_eq!(
            report.failures[0].addon_id,
            "org.example.dev-fixture-broken"
        );
        assert!(report.entries.iter().all(|e| !e.in_library), "{report:?}");
        assert!(
            report.entries.iter().all(|e| e.catalog_entry.is_some()),
            "{report:?}"
        );
        assert!(
            report.entries.iter().all(|e| e
                .provenance
                .iter()
                .all(|p| p.freshness == Some(CacheFreshness::Live))),
            "{report:?}"
        );
        // The shared title keeps both addons' provenance.
        let shared = report
            .entries
            .iter()
            .find(|e| e.item.id.to_string() == "imdb:tt0000001")
            .unwrap();
        assert_eq!(shared.provenance.len(), 2, "{:?}", shared.provenance);

        // Plain search is the same results flattened (served from
        // fresh cache here; ids, titles, and errors identical).
        let plain = svc.search("fixture", None).await.unwrap();
        let report_ids: Vec<String> = report
            .entries
            .iter()
            .map(|e| e.item.id.to_string())
            .collect();
        let plain_ids: Vec<String> = plain
            .entries
            .iter()
            .map(|e| e.item.id.to_string())
            .collect();
        assert_eq!(plain_ids, report_ids);
        let plain_titles: Vec<&str> = plain
            .entries
            .iter()
            .map(|e| e.item.title.as_str())
            .collect();
        let report_titles: Vec<&str> = report
            .entries
            .iter()
            .map(|e| e.item.title.as_str())
            .collect();
        assert_eq!(plain_titles, report_titles);
        assert_eq!(plain.errors, report.errors);

        // Blank query: no fan-out, default/Unknown.
        let blank = svc.search_report("  ", None).await.unwrap();
        assert_eq!(blank, MergedSearchResults::default());
        assert_eq!(blank.outcome, SearchOutcome::Unknown);

        // Nothing installed: no catalog queried at all.
        let empty = service().search_report("fixture", None).await.unwrap();
        assert_eq!(
            empty.outcome,
            SearchOutcome::NoSearchableCatalogs,
            "{empty:?}"
        );
        assert_eq!(empty.queried_catalogs, Some(0), "{empty:?}");
        assert_eq!(empty.succeeded_catalogs, Some(0), "{empty:?}");
        assert_eq!(empty.failed_catalogs, 0, "{empty:?}");
        assert!(empty.entries.is_empty() && empty.failures.is_empty());
    }

    /// W7 singleflight: 16 concurrent cold catalogs() coalesce to
    /// one request per catalog (was 16 per catalog); same for
    /// details(). The 150 ms fixture delay keeps the leader in
    /// flight while the other callers arrive.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_catalogs_and_details_coalesce_to_one_fetch() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/a/catalog/movie/top.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000001","type":"movie","name":"Fixture Film One"}]}"#,
            )
            .with_delay(Duration::from_millis(150)),
        );
        server.set_route(
            "/a/catalog/series/top.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000010","type":"series","name":"Fixture Show"}]}"#,
            )
            .with_delay(Duration::from_millis(150)),
        );
        server.set_route(
            "/a/meta/movie/tt0000001.json",
            FixtureResponse::json(
                r#"{"meta":{"id":"tt0000001","type":"movie","name":"Fixture Film One"}}"#,
            )
            .with_delay(Duration::from_millis(150)),
        );
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();

        let mut tasks = Vec::new();
        for _ in 0..16 {
            let svc = svc.clone();
            tasks.push(tokio::spawn(async move {
                svc.catalogs(&CatalogQuery::browse()).await.unwrap()
            }));
        }
        let mut entry = None;
        for task in tasks {
            let page = task.await.unwrap();
            assert!(page.rows.iter().all(|r| r.error.is_none()), "{page:?}");
            entry = entry.or_else(|| page.rows[0].entries.first().cloned());
        }
        assert_eq!(server.hits("/a/catalog/movie/top.json"), 1);
        assert_eq!(server.hits("/a/catalog/series/top.json"), 1);
        assert!(
            svc.inner.inflight.lock().unwrap().is_empty(),
            "gate map bounded by in-flight keys"
        );

        let entry = entry.expect("catalog entry");
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let (svc, entry) = (svc.clone(), entry.clone());
            tasks.push(tokio::spawn(
                async move { svc.details(&entry).await.unwrap() },
            ));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(server.hits("/a/meta/movie/tt0000001.json"), 1);
        assert!(svc.inner.inflight.lock().unwrap().is_empty());
    }

    /// W7 SWR: catalogs_cached paints from cache with zero
    /// network (pending placeholders when cold, stale rows when
    /// expired), and catalogs_swr's background refresh lands the
    /// live page.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn catalogs_cached_paints_without_network_and_swr_refreshes() {
        let server = FixtureServer::start().await;
        let svc = service();
        svc.install_extension(&server.url("/a")).await.unwrap();

        // Cold: every browse row pending, no catalog request made.
        let cold = svc.catalogs_cached(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(cold.pending_rows.len(), cold.report.page.rows.len());
        assert!(cold.is_partial());
        assert_eq!(server.hits("/catalog/"), 0);

        // SWR: cached page now, refreshed page from the handle.
        let (cached, refresh) = svc.catalogs_swr(&CatalogQuery::browse()).await.unwrap();
        assert!(cached.is_partial());
        let refreshed = refresh.await.unwrap().unwrap();
        assert!(refreshed.page.rows.iter().any(|r| !r.entries.is_empty()));
        let hits_after_refresh = server.hits("/catalog/");
        assert!(hits_after_refresh > 0);

        // Warm: cache-first paints real rows, nothing pending, and
        // still spends no network.
        let warm = svc.catalogs_cached(&CatalogQuery::browse()).await.unwrap();
        assert!(!warm.is_partial(), "{warm:?}");
        assert!(warm
            .report
            .page
            .rows
            .iter()
            .any(|r| !r.entries.is_empty() && r.from_cache));
        assert_eq!(server.hits("/catalog/"), hits_after_refresh);
    }
}
