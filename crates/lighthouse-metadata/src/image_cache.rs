//! Bounded on-disk image (poster/backdrop) cache.
//!
//! Rules, all enforced before bytes reach the UI:
//! - Artwork URLs are addon-supplied, so they are fetched under the
//!   public-egress policy: `https` on port 443 to a globally routable
//!   host, no embedded credentials. Loopback/private/link-local
//!   literals and local-use hostnames (`*.local`, `*.internal`, …) are
//!   refused before any request. Plain `http` to loopback is allowed
//!   only when the cache was explicitly constructed with
//!   [`ImageCacheConfig::allow_local_http`] (dev fixture addons/tests;
//!   default off). The client is always built internally by
//!   `lighthouse_addon::build_client_for(lighthouse_addon::TrustClass::Public)` — there is no `with_client`
//!   constructor, so callers cannot supply a lax client to skip policy.
//!   The final URL after redirects is re-validated against the same
//!   policy.
//! - Content-Type allowlist: `image/jpeg`, `image/png`, `image/webp`,
//!   verified against the payload's structure — magic bytes, a minimum
//!   length, and the format trailer (JPEG EOI, PNG IEND, WebP RIFF size)
//!   — so a mislabeled, hostile, or truncated body is rejected, not
//!   cached. Cache hits revalidate head/tail structure, so an entry
//!   corrupted or truncated on disk self-heals by refetch.
//! - Only cache-owned files are managed: a 64-char lowercase-hex
//!   SHA-256 stem plus a known extension, as a regular file.
//!   Symlinks at a cache path are never followed or served, and
//!   foreign files in the directory are never counted or deleted by
//!   `stats`/`prune`/`clear`. An mtime implausibly far in the future
//!   counts as expired rather than fresh forever.
//! - Per-image byte cap enforced while streaming, and a total-size bound
//!   enforced by evicting least-recently-used files (mtime = last use;
//!   cache hits touch the file).
//! - TTL expiry, hashed filenames (SHA-256 of the URL — the URL itself,
//!   which may carry tokens, never appears on disk), atomic write via
//!   temp file + rename in the same directory.
//!
//! No image decoding/resizing here; that belongs to the UI layer.
//! The *decoded*-image budget contract does live here, as associated
//! constants/`const fn`s on [`ImageCache`], so the UI layer sizes its
//! decode batches, hero candidates, and pinned stills from the same
//! arithmetic instead of caps chosen in isolation (audit F1/F2: a
//! 120-poster batch into a 61–95-entry resident budget, and 4 hero
//! candidates plus a 24-still pinned spine into a 24 MiB backdrop
//! budget, each evicted their own decodes before paint). The decode
//! *concurrency* contract lives here too, as [`DecodeGate`]: one
//! shared gate bounds how many decodes run at once and how many jobs
//! may queue behind them (audit F4: fetches were semaphore-bounded,
//! decodes spawned unbounded — up to 120 poster jobs plus an uncapped
//! artwork batch, each with a 64 MiB decoder-alloc ceiling).

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use url::{Host, Url};

use crate::service::redact_text;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageCacheConfig {
    /// Total bytes the cache directory may hold (default 256 MiB).
    pub max_total_bytes: u64,
    /// Largest single image accepted (default 8 MiB).
    pub max_image_bytes: u64,
    /// Entries older than this (by last use) are expired (default 30 days).
    pub ttl: Duration,
    /// Allow plain `http` (and non-443 `https`) to loopback hosts only.
    /// For dev fixture addons and tests; default `false`, and never
    /// widens the policy for non-loopback hosts.
    pub allow_local_http: bool,
}

impl Default for ImageCacheConfig {
    fn default() -> Self {
        Self {
            max_total_bytes: 256 * 1024 * 1024,
            max_image_bytes: 8 * 1024 * 1024,
            ttl: Duration::from_secs(30 * 24 * 60 * 60),
            allow_local_http: false,
        }
    }
}

/// Manual `Display`/`Debug` (S4/S6): payloads are redacted at
/// formatting time — the content type in particular is a raw
/// server-controlled header that must never echo verbatim.
pub enum ImageCacheError {
    InvalidUrl(String),
    Network(String),
    HttpStatus(u16),
    UnsupportedContentType(String),
    InvalidImage(&'static str),
    TooLarge { limit: u64 },
    InvalidConfig(String),
    Io(std::io::Error),
}

impl fmt::Display for ImageCacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(msg) => write!(f, "invalid image URL: {}", redact_text(msg)),
            Self::Network(msg) => write!(f, "image request failed: {}", redact_text(msg)),
            Self::HttpStatus(status) => write!(f, "image server returned HTTP {status}"),
            Self::UnsupportedContentType(kind) => {
                write!(f, "unsupported image content type: {}", redact_text(kind))
            }
            Self::InvalidImage(kind) => {
                write!(f, "image payload does not match its declared type ({kind})")
            }
            Self::TooLarge { limit } => {
                write!(f, "image exceeds the {limit}-byte per-image cap")
            }
            Self::InvalidConfig(msg) => {
                write!(f, "invalid image cache configuration: {}", redact_text(msg))
            }
            Self::Io(error) => {
                write!(
                    f,
                    "image cache io error: {}",
                    redact_text(&error.to_string())
                )
            }
        }
    }
}

impl fmt::Debug for ImageCacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        macro_rules! tuple {
            ($name:literal, $value:expr) => {
                f.debug_tuple($name).field(&redact_text($value)).finish()
            };
        }
        match self {
            Self::InvalidUrl(msg) => tuple!("InvalidUrl", msg),
            Self::Network(msg) => tuple!("Network", msg),
            Self::HttpStatus(status) => f.debug_tuple("HttpStatus").field(status).finish(),
            Self::UnsupportedContentType(kind) => tuple!("UnsupportedContentType", kind),
            Self::InvalidImage(kind) => f.debug_tuple("InvalidImage").field(kind).finish(),
            Self::TooLarge { limit } => f.debug_struct("TooLarge").field("limit", limit).finish(),
            Self::InvalidConfig(msg) => tuple!("InvalidConfig", msg),
            Self::Io(error) => f
                .debug_tuple("Io")
                .field(&redact_text(&error.to_string()))
                .finish(),
        }
    }
}

impl std::error::Error for ImageCacheError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ImageCacheError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageCacheStats {
    pub files: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub removed_expired: usize,
    pub removed_evicted: usize,
    pub stats: ImageCacheStats,
}

#[derive(Debug)]
pub struct ImageCache {
    dir: PathBuf,
    client: lighthouse_addon::AddonClient,
    config: ImageCacheConfig,
    /// Singleflight gates for in-flight cold fetches, keyed by the
    /// URL's SHA-256 stem (the cache filename stem). Bounded by the
    /// number of distinct URLs currently being fetched: the last
    /// holder of a gate removes its entry (see [`InflightFetch`]).
    inflight: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Bounds distinct-URL downloads in flight (singleflight only
    /// coalesces the *same* URL): without it a 95-poster batch opens
    /// 95 sockets and buffers up to 95 × `max_image_bytes` in RAM.
    download_gate: tokio::sync::Semaphore,
    /// Tracked cache-owned bytes, `None` until the first full scan
    /// (first download or explicit `prune`). Lets a download skip
    /// the O(files) prune scan while the tracked total is within
    /// bound — previously *every* download scanned/stat'ed the whole
    /// directory, so filling a 2,000-file cache cost O(n²) stats on
    /// the async executor. External changes to the directory can
    /// drift the count; explicit `prune`/`stats` always rescan, and
    /// drift only ever delays eviction until the tracked total
    /// crosses the bound (expired entries are still refused on
    /// access). One `ImageCache` per directory is assumed.
    tracked_bytes: Mutex<Option<u64>>,
}

/// RAII handle for one caller's share of a singleflight gate.
/// Dropping it removes the map entry when this was the last holder
/// besides the map itself, so `inflight` never accumulates entries
/// for URLs nobody is fetching (including on panic/cancellation).
struct InflightFetch<'a> {
    cache: &'a ImageCache,
    key: String,
    gate: Arc<tokio::sync::Mutex<()>>,
}

impl Drop for InflightFetch<'_> {
    fn drop(&mut self) {
        // Poison recovery, as in DecodeGate::lock: Drop must not panic.
        let mut inflight = self
            .cache
            .inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Give up this share while the map is locked. Fields are only
        // dropped after this function, so two holders leaving at once
        // would each still see the other and leave the entry behind.
        drop(std::mem::take(&mut self.gate));
        if inflight
            .get(&self.key)
            .is_some_and(|gate| Arc::strong_count(gate) == 1)
        {
            inflight.remove(&self.key);
        }
    }
}

const EXTENSIONS: [&str; 3] = ["jpg", "png", "webp"];

/// Decoded-image budget contract (audit F1/F2), consumed by the UI
/// layer's decode pipeline. Entry sizes are full-variant BGRA bytes
/// (`width × height × 4`); smaller sources account less, so every
/// cap derived here is a worst-case-safe ceiling, never an estimate.
/// Batch/candidate caps are *computed* from budget ÷ entry size at
/// compile time — they cannot drift from the budgets they feed, and
/// the `const fn` helpers subtract already-resident/pinned bytes so
/// caps compose with live occupancy instead of assuming empty caches.
impl ImageCache {
    /// Decoded-poster resident budget, all poster variants combined.
    pub const POSTER_DECODED_BUDGET_BYTES: usize = 48 * 1024 * 1024;
    /// Decoded wide-artwork resident budget: hero, detail backdrop,
    /// and Continue Watching stills share this one budget.
    pub const BACKDROP_DECODED_BUDGET_BYTES: usize = 24 * 1024 * 1024;
    /// Decoded episode-thumbnail resident budget (its own, so stills
    /// never compete with the hero crossfade).
    pub const EPISODE_DECODED_BUDGET_BYTES: usize = 8 * 1024 * 1024;

    /// Compact-tier grid poster, 296×444.
    pub const POSTER_COMPACT_ENTRY_BYTES: usize = 296 * 444 * 4;
    /// Standard-tier grid poster, 336×504.
    pub const POSTER_STANDARD_ENTRY_BYTES: usize = 336 * 504 * 4;
    /// Large/XL-tier grid poster, 368×552.
    pub const POSTER_LARGE_ENTRY_BYTES: usize = 368 * 552 * 4;
    /// Detail-header poster, 464×696 (same poster budget).
    pub const DETAIL_POSTER_ENTRY_BYTES: usize = 464 * 696 * 4;
    /// Home hero backdrop, 1920×1080.
    pub const HERO_ENTRY_BYTES: usize = 1920 * 1080 * 4;
    /// Detail-page backdrop, 1600×900 (same backdrop budget).
    pub const DETAIL_BACKDROP_ENTRY_BYTES: usize = 1600 * 900 * 4;
    /// Continue Watching card still, 640×360 (same backdrop budget).
    pub const CW_ENTRY_BYTES: usize = 640 * 360 * 4;
    /// Episode still, 320×180.
    pub const EPISODE_ENTRY_BYTES: usize = 320 * 180 * 4;

    /// How many full-size entries of `entry_bytes` fit resident in
    /// `budget_bytes`. Zero for a degenerate entry size.
    pub const fn resident_capacity(budget_bytes: usize, entry_bytes: usize) -> usize {
        match budget_bytes.checked_div(entry_bytes) {
            Some(capacity) => capacity,
            None => 0,
        }
    }

    /// Largest decode batch of `entry_bytes` entries that can land
    /// without evicting itself: resident capacity of the budget
    /// *remaining* after `reserved_bytes` (already-resident entries
    /// that must stay — frame-pinned visible tiles, other variants
    /// sharing the budget), capped at `requested`. Queueing more
    /// than this guarantees evict-before-paint thrash (F1); callers
    /// should also stop scanning candidates once this many jobs are
    /// queued, and queue visible tiles first.
    pub const fn decode_batch_cap(
        budget_bytes: usize,
        entry_bytes: usize,
        reserved_bytes: usize,
        requested: usize,
    ) -> usize {
        let room = budget_bytes.saturating_sub(reserved_bytes);
        let capacity = Self::resident_capacity(room, entry_bytes);
        if requested < capacity {
            requested
        } else {
            capacity
        }
    }

    /// Empty-cache poster decode batch caps per tier (95/74/61; the
    /// old flat 120 exceeded every tier). With anything already
    /// resident, use [`Self::decode_batch_cap`] with those bytes
    /// reserved instead of these ceilings.
    pub const POSTER_COMPACT_DECODE_BATCH_CAP: usize = Self::resident_capacity(
        Self::POSTER_DECODED_BUDGET_BYTES,
        Self::POSTER_COMPACT_ENTRY_BYTES,
    );
    pub const POSTER_STANDARD_DECODE_BATCH_CAP: usize = Self::resident_capacity(
        Self::POSTER_DECODED_BUDGET_BYTES,
        Self::POSTER_STANDARD_ENTRY_BYTES,
    );
    pub const POSTER_LARGE_DECODE_BATCH_CAP: usize = Self::resident_capacity(
        Self::POSTER_DECODED_BUDGET_BYTES,
        Self::POSTER_LARGE_ENTRY_BYTES,
    );
    pub const DETAIL_POSTER_DECODE_BATCH_CAP: usize = Self::resident_capacity(
        Self::POSTER_DECODED_BUDGET_BYTES,
        Self::DETAIL_POSTER_ENTRY_BYTES,
    );
    /// Episode-still decode batch cap (36): queueing a whole season
    /// past this evicts early stills before they are revisited.
    pub const EPISODE_DECODE_BATCH_CAP: usize = Self::resident_capacity(
        Self::EPISODE_DECODED_BUDGET_BYTES,
        Self::EPISODE_ENTRY_BYTES,
    );

    /// Hero candidates worth decoding: the resident hero plus one
    /// crossfade partner. More candidates cannot co-reside in the
    /// backdrop budget (4 × hero > budget) and ping-pong evict each
    /// other on every decode trigger (F2).
    pub const MAX_HERO_CANDIDATES: usize = 2;

    /// Whether `cw_stills` pinned Continue Watching stills,
    /// `hero_candidates` heroes, and `detail_backdrops` detail
    /// backdrops can all be resident in the backdrop budget at once.
    /// Pinned entries are eviction-exempt, so a plan that does not
    /// fit here exceeds the budget permanently, not temporarily.
    /// Counts saturate: hostile inputs report `false`, never wrap.
    pub const fn backdrop_plan_fits(
        cw_stills: usize,
        hero_candidates: usize,
        detail_backdrops: usize,
    ) -> bool {
        let total = cw_stills
            .saturating_mul(Self::CW_ENTRY_BYTES)
            .saturating_add(hero_candidates.saturating_mul(Self::HERO_ENTRY_BYTES))
            .saturating_add(detail_backdrops.saturating_mul(Self::DETAIL_BACKDROP_ENTRY_BYTES));
        total <= Self::BACKDROP_DECODED_BUDGET_BYTES
    }

    /// Hero candidates (≤ [`Self::MAX_HERO_CANDIDATES`]) that fit
    /// beside `cw_stills` pinned stills and `detail_backdrops`
    /// detail backdrops. Note the arithmetic the UI must respect:
    /// pinning a full 24-entry spine — or even the 20 rendered
    /// tiles — leaves room for *zero* heroes at current variant
    /// sizes; 18 stills leave room for one, 9 for the crossfade
    /// pair. Pinning more than that means shrinking the CW variant
    /// or giving it a separate budget, not raising this cap.
    pub const fn max_hero_candidates_beside_cw(cw_stills: usize, detail_backdrops: usize) -> usize {
        let reserved = cw_stills
            .saturating_mul(Self::CW_ENTRY_BYTES)
            .saturating_add(detail_backdrops.saturating_mul(Self::DETAIL_BACKDROP_ENTRY_BYTES));
        Self::decode_batch_cap(
            Self::BACKDROP_DECODED_BUDGET_BYTES,
            Self::HERO_ENTRY_BYTES,
            reserved,
            Self::MAX_HERO_CANDIDATES,
        )
    }

    /// Continue Watching stills that can stay pinned beside
    /// `hero_candidates` heroes and `detail_backdrops` detail
    /// backdrops without permanently exceeding the backdrop budget.
    pub const fn max_cw_stills_beside_heroes(
        hero_candidates: usize,
        detail_backdrops: usize,
    ) -> usize {
        let reserved = hero_candidates
            .saturating_mul(Self::HERO_ENTRY_BYTES)
            .saturating_add(detail_backdrops.saturating_mul(Self::DETAIL_BACKDROP_ENTRY_BYTES));
        Self::resident_capacity(
            Self::BACKDROP_DECODED_BUDGET_BYTES.saturating_sub(reserved),
            Self::CW_ENTRY_BYTES,
        )
    }

    /// CW stills pinnable beside one resident hero (18).
    pub const CW_STILLS_BESIDE_ONE_HERO: usize = Self::max_cw_stills_beside_heroes(1, 0);
    /// CW stills pinnable beside the hero crossfade pair (9).
    pub const CW_STILLS_BESIDE_HERO_CROSSFADE: usize =
        Self::max_cw_stills_beside_heroes(Self::MAX_HERO_CANDIDATES, 0);

    /// Decodes running at once across *all* variants/caches (F4).
    /// Each decode's transient ceiling is the 64 MiB decoder alloc
    /// limit plus crop/resize copies outside that limit, so this —
    /// not the executor's thread count — must bound parallelism:
    /// 4 keeps the decoder-alloc ceiling at 256 MiB where the old
    /// unbounded spawn allowed 120+ concurrent worst cases.
    pub const MAX_CONCURRENT_DECODES: usize = 4;
    /// Decode jobs admitted to wait behind the running ones (F4).
    /// Larger than the biggest legitimate single batch
    /// ([`Self::POSTER_COMPACT_DECODE_BATCH_CAP`], 95) so one full
    /// batch always fits, but finite: repeated decode triggers
    /// cannot accumulate unbounded queued jobs holding paths.
    /// Jobs past the cap are rejected at admission, not queued.
    pub const MAX_QUEUED_DECODES: usize = 128;
    /// Total jobs one shared gate admits at once (running + queued).
    /// The dedup/prune bound for any admission scan: tracking more
    /// candidates than this can never admit more jobs.
    pub const MAX_ADMITTED_DECODES: usize = Self::MAX_CONCURRENT_DECODES + Self::MAX_QUEUED_DECODES;
    /// Largest legitimate single decode batch across all pipelines
    /// (compact posters). Every per-pipeline cap below/at the tier
    /// caps is ≤ this, and this is ≤ [`Self::MAX_ADMITTED_DECODES`],
    /// so one full batch always fits an empty shared gate.
    pub const MAX_DECODE_BATCH_CAP: usize = Self::POSTER_COMPACT_DECODE_BATCH_CAP;
    /// Continue Watching stills the UI may pin at once: exactly the
    /// spine that still leaves room for the hero crossfade pair in
    /// the backdrop budget. Pinning past this (the old 24-entry
    /// spine) leaves room for zero heroes — truncate the pin list
    /// to this, in rail order, instead of pinning every tile.
    pub const CW_PIN_CAP: usize = Self::CW_STILLS_BESIDE_HERO_CROSSFADE;
    /// One backdrop-pipeline decode batch: the pinned CW spine plus
    /// the hero crossfade pair — or, with a detail backdrop open,
    /// the spine plus one hero plus that backdrop (same total by
    /// [`Self::max_hero_candidates_beside_cw`]). Scanning/decoding
    /// past this only queues art that cannot co-reside.
    pub const BACKDROP_DECODE_BATCH_CAP: usize = Self::CW_PIN_CAP + Self::MAX_HERO_CANDIDATES;

    /// A fresh [`DecodeGate`] at the contract caps. The UI layer
    /// creates exactly one, stores it, and clones it into every
    /// poster/artwork/episode decode job — a gate per pipeline
    /// would multiply the concurrency bound by the pipeline count.
    pub fn decode_gate() -> DecodeGate {
        DecodeGate::default()
    }

    /// Artwork downloads in flight at once across distinct URLs
    /// (mirrors the addon fan-out semaphore of 8). Bounds sockets
    /// and buffered bodies: worst case
    /// `MAX_CONCURRENT_FETCHES × max_image_bytes` (64 MiB at
    /// defaults) instead of one buffer per queued poster.
    pub const MAX_CONCURRENT_FETCHES: usize = 8;
    /// Largest accepted image dimension per side, when the header
    /// declares one. A 100 MP "poster" is a decode bomb, not
    /// artwork (PERFORMANCE row 24); hi-res hero art (≤3840×2160)
    /// and print-size posters (≤2000×3000) sit far below this.
    pub const MAX_IMAGE_DIMENSION: u32 = 8192;
    /// Largest accepted declared pixel count (50 MP).
    pub const MAX_IMAGE_PIXELS: u64 = 50_000_000;
}

/// Display-size decode hint for one artwork variant: the UI decodes
/// (off the UI thread, through [`DecodeGate`]) at no more than this
/// size, never full-size-then-scale per frame. The addon protocol
/// has no server-side resize, so the hint does not change what is
/// downloaded or cached (the hi-res original stays on disk for
/// larger variants); it sizes the decode target, the resident-byte
/// accounting, and the batch cap from the same numbers.
///
/// Virtualization contract for the UI layer (sibling-owned): only
/// request/decode tiles on screen plus one buffer row/column in the
/// scroll direction; cap each trigger's batch with
/// [`Self::batch_cap`] against the variant budget minus resident
/// bytes, visible tiles first; cancel/drop admissions for tiles
/// that scroll out before they start (dropping a
/// [`DecodeAdmission`] frees its queue slot).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeSizeHint {
    pub max_width: u32,
    pub max_height: u32,
}

impl DecodeSizeHint {
    pub const fn new(max_width: u32, max_height: u32) -> Self {
        Self {
            max_width,
            max_height,
        }
    }
    /// Grid poster tiers + detail poster (poster budget).
    pub const POSTER_COMPACT: Self = Self::new(296, 444);
    pub const POSTER_STANDARD: Self = Self::new(336, 504);
    pub const POSTER_LARGE: Self = Self::new(368, 552);
    pub const DETAIL_POSTER: Self = Self::new(464, 696);
    /// Wide artwork (backdrop budget): hero, detail backdrop,
    /// Continue Watching still.
    pub const HERO: Self = Self::new(1920, 1080);
    pub const DETAIL_BACKDROP: Self = Self::new(1600, 900);
    pub const CW_STILL: Self = Self::new(640, 360);
    /// Episode still (episode budget).
    pub const EPISODE: Self = Self::new(320, 180);

    /// Full-variant BGRA resident bytes (`width × height × 4`),
    /// matching the `*_ENTRY_BYTES` accounting.
    pub const fn resident_bytes(self) -> usize {
        (self.max_width as usize)
            .saturating_mul(self.max_height as usize)
            .saturating_mul(4)
    }

    /// Decode batch cap for this variant within `budget_bytes`
    /// after `reserved_bytes` already resident/pinned.
    pub const fn batch_cap(
        self,
        budget_bytes: usize,
        reserved_bytes: usize,
        requested: usize,
    ) -> usize {
        ImageCache::decode_batch_cap(
            budget_bytes,
            self.resident_bytes(),
            reserved_bytes,
            requested,
        )
    }

    /// Size to decode a `src_width`×`src_height` source at: scaled
    /// down to fit the hint, aspect preserved, never upscaled.
    /// `(0, 0)` for a degenerate source or hint.
    pub fn target_size(self, src_width: u32, src_height: u32) -> (u32, u32) {
        if src_width == 0 || src_height == 0 || self.max_width == 0 || self.max_height == 0 {
            return (0, 0);
        }
        if src_width <= self.max_width && src_height <= self.max_height {
            return (src_width, src_height);
        }
        // Cross-multiply in u64: whichever side binds decides.
        if u64::from(self.max_width) * u64::from(src_height)
            <= u64::from(self.max_height) * u64::from(src_width)
        {
            let height = (u64::from(src_height) * u64::from(self.max_width) / u64::from(src_width))
                .max(1) as u32;
            (self.max_width, height)
        } else {
            let width = (u64::from(src_width) * u64::from(self.max_height) / u64::from(src_height))
                .max(1) as u32;
            (width, self.max_height)
        }
    }
}

/// Declared pixel dimensions from an image header, without
/// decoding: PNG IHDR, JPEG SOF segment scan, WebP VP8/VP8L/VP8X.
/// `None` when the header does not declare parseable dimensions
/// (the UI then decodes with its own limits; the cache only
/// *rejects* a download whose declared size exceeds
/// [`ImageCache::MAX_IMAGE_DIMENSION`]/[`ImageCache::MAX_IMAGE_PIXELS`]).
/// Lets the UI compute [`DecodeSizeHint::target_size`] before
/// handing bytes to the decoder.
pub fn image_dimensions(ext: &str, bytes: &[u8]) -> Option<(u32, u32)> {
    match ext {
        "png" => {
            // Signature(8) + length(4) + "IHDR"(4) + width/height BE.
            let width = u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?);
            let height = u32::from_be_bytes(bytes.get(20..24)?.try_into().ok()?);
            (width > 0 && height > 0).then_some((width, height))
        }
        "jpg" => {
            // Walk segments: FF <marker> <len:u16be incl. itself>.
            // SOF0..SOF15 (except DHT/JPG/DAC) carry precision(1) +
            // height/width BE. Standalone markers have no length.
            let mut i = 2usize; // past SOI
            loop {
                if bytes.get(i) != Some(&0xFF) {
                    return None;
                }
                let marker = *bytes.get(i + 1)?;
                match marker {
                    0xD8 | 0x01 | 0xD0..=0xD7 => i += 2,
                    0xDA | 0xD9 => return None, // SOS/EOI before SOF
                    0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                        let height = u32::from(u16::from_be_bytes(
                            bytes.get(i + 5..i + 7)?.try_into().ok()?,
                        ));
                        let width = u32::from(u16::from_be_bytes(
                            bytes.get(i + 7..i + 9)?.try_into().ok()?,
                        ));
                        return (width > 0 && height > 0).then_some((width, height));
                    }
                    _ => {
                        let len = usize::from(u16::from_be_bytes(
                            bytes.get(i + 2..i + 4)?.try_into().ok()?,
                        ));
                        if len < 2 {
                            return None;
                        }
                        i += 2 + len;
                    }
                }
            }
        }
        "webp" => {
            // RIFF/WEBP + chunk tag at 12, chunk data at 20.
            match bytes.get(12..16)? {
                b"VP8X" => {
                    let le24 = |at: usize| -> Option<u32> {
                        Some(
                            u32::from(*bytes.get(at)?)
                                | u32::from(*bytes.get(at + 1)?) << 8
                                | u32::from(*bytes.get(at + 2)?) << 16,
                        )
                    };
                    Some((le24(24)? + 1, le24(27)? + 1))
                }
                b"VP8L" => {
                    // Signature byte 0x2F, then 14-bit (w-1), 14-bit (h-1).
                    if bytes.get(20) != Some(&0x2F) {
                        return None;
                    }
                    let bits = u32::from_le_bytes(bytes.get(21..25)?.try_into().ok()?);
                    Some(((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1))
                }
                b"VP8 " => {
                    // Frame tag(3) + magic 9D 01 2A + 14-bit dims.
                    if bytes.get(23..26)? != [0x9D, 0x01, 0x2A] {
                        return None;
                    }
                    let width =
                        u32::from(u16::from_le_bytes(bytes.get(26..28)?.try_into().ok()?) & 0x3FFF);
                    let height =
                        u32::from(u16::from_le_bytes(bytes.get(28..30)?.try_into().ok()?) & 0x3FFF);
                    (width > 0 && height > 0).then_some((width, height))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Shared decode-concurrency gate (audit F4): bounds both how many
/// decodes run at once and how many admitted jobs queue behind them,
/// in admission (FIFO) order so a detail/hero job admitted first is
/// not starved behind a grid batch admitted after it.
///
/// Executor-agnostic (mutex + condvar, no async runtime): admission
/// is non-blocking and happens on the caller's thread *before* the
/// job is claimed/spawned; the blocking wait happens inside the
/// background job. Intended use:
///
/// ```ignore
/// let Some(admission) = gate.try_admit() else {
///     continue; // queue full: leave the job unclaimed, retry next trigger
/// };
/// spawn_background(move || {
///     let _permit = admission.acquire(); // blocks off the UI thread
///     decode_file(/* … */)
/// });
/// ```
///
/// Dropping an admission before [`DecodeAdmission::acquire`] cancels
/// it and frees its queue slot; dropping the permit releases the
/// running slot. Never call `acquire` on the UI thread.
///
/// The app stores exactly one gate (from [`ImageCache::decode_gate`])
/// and routes every pipeline through [`DecodeGate::try_admit_batch`]
/// with that pipeline's budget-contract cap, so poster, backdrop,
/// and episode triggers share one concurrency/queue bound and one
/// dedup/prune discipline instead of three local caps.
#[derive(Debug, Clone)]
pub struct DecodeGate {
    inner: Arc<DecodeGateInner>,
}

#[derive(Debug)]
struct DecodeGateInner {
    max_concurrent: usize,
    max_queued: usize,
    state: Mutex<DecodeGateState>,
    ready: Condvar,
}

#[derive(Debug, Default)]
struct DecodeGateState {
    running: usize,
    /// Tickets admitted but not yet running; the smallest starts
    /// next. A set (not a cancelled-ticket log) so admit/drop churn
    /// behind a live waiter cannot grow gate state past the queue
    /// cap: dropping an admission removes its ticket outright.
    waiting: BTreeSet<u64>,
    next_ticket: u64,
}

impl Default for DecodeGate {
    fn default() -> Self {
        Self::new(
            ImageCache::MAX_CONCURRENT_DECODES,
            ImageCache::MAX_QUEUED_DECODES,
        )
    }
}

impl DecodeGate {
    /// Gate with explicit caps. `max_concurrent` clamps to at least
    /// 1 — a zero cap would deadlock every decode instead of
    /// bounding it; `max_queued` may be 0 (admit only what can run
    /// immediately, counting jobs already running).
    pub fn new(max_concurrent: usize, max_queued: usize) -> Self {
        Self {
            inner: Arc::new(DecodeGateInner {
                max_concurrent: max_concurrent.max(1),
                max_queued,
                state: Mutex::new(DecodeGateState::default()),
                ready: Condvar::new(),
            }),
        }
    }

    pub fn max_concurrent(&self) -> usize {
        self.inner.max_concurrent
    }

    pub fn max_queued(&self) -> usize {
        self.inner.max_queued
    }

    /// Decodes currently holding a permit.
    pub fn running(&self) -> usize {
        self.lock().running
    }

    /// Admitted jobs not yet running.
    pub fn queued(&self) -> usize {
        self.lock().waiting.len()
    }

    /// Admit one decode job if running + queued is below
    /// `max_concurrent + max_queued`; `None` when full. The caller
    /// must treat `None` as "not claimed, retry on a later trigger"
    /// — never spawn the job anyway, or the bound is void.
    pub fn try_admit(&self) -> Option<DecodeAdmission> {
        let mut state = self.lock();
        if state.running + state.waiting.len() >= self.inner.max_concurrent + self.inner.max_queued
        {
            return None;
        }
        let ticket = state.next_ticket;
        state.next_ticket = state.next_ticket.wrapping_add(1);
        state.waiting.insert(ticket);
        Some(DecodeAdmission {
            gate: self.clone(),
            ticket,
            acquired: false,
        })
    }

    /// Jobs this gate can still admit right now (running + queued
    /// subtracted from the admission cap). Advisory — admission is
    /// still decided per job by [`Self::try_admit`].
    pub fn remaining_admission_capacity(&self) -> usize {
        let state = self.lock();
        (self.inner.max_concurrent + self.inner.max_queued)
            .saturating_sub(state.running + state.waiting.len())
    }

    /// Admit a bounded, deduped batch from a candidate scan — the
    /// one wrapper every decode pipeline (poster/artwork/episode)
    /// calls on the single gate the app stores, instead of each
    /// pipeline hand-rolling its own cap + seen-set + spawn loop.
    ///
    /// Semantics, all bounds enforced here so callers cannot drift:
    /// - `cap` is the pipeline's consumption cap from the budget
    ///   contract (tier poster caps, [`ImageCache::BACKDROP_DECODE_BATCH_CAP`],
    ///   [`ImageCache::EPISODE_DECODE_BATCH_CAP`], …), further
    ///   clamped to this gate's remaining admission capacity — a
    ///   huge `cap` cannot size an unbounded dedup set or job vec.
    /// - Candidates are consumed in iterator (priority) order,
    ///   first occurrence wins; duplicates of an already-admitted
    ///   candidate consume neither a slot nor cap. Dedup is a scan
    ///   of the admitted vec (≤ [`ImageCache::MAX_ADMITTED_DECODES`]
    ///   entries), so no hash set is allocated per trigger.
    /// - The scan is pruned, not just the result: once `cap` unique
    ///   jobs are admitted, or the gate rejects one, no further
    ///   candidate is pulled. An unbounded source (catalog rows,
    ///   path maps) is never walked past what can actually run;
    ///   unadmitted candidates stay unclaimed for the next trigger.
    ///
    /// Claim-then-spawn order for callers: admit first, then claim
    /// the key in the resident cache; if the claim fails (already
    /// resident/in flight), drop the admission to free its slot.
    /// Never claim first and spawn on `None` — that voids the bound.
    pub fn try_admit_batch<K, I>(&self, candidates: I, cap: usize) -> Vec<(K, DecodeAdmission)>
    where
        K: PartialEq,
        I: IntoIterator<Item = K>,
    {
        let cap = cap.min(self.remaining_admission_capacity());
        let mut admitted: Vec<(K, DecodeAdmission)> = Vec::with_capacity(cap);
        let mut candidates = candidates.into_iter();
        while admitted.len() < cap {
            let Some(candidate) = candidates.next() else {
                break;
            };
            if admitted.iter().any(|(key, _)| *key == candidate) {
                continue;
            }
            match self.try_admit() {
                Some(admission) => admitted.push((candidate, admission)),
                // Gate filled since the capacity check (another
                // pipeline admitted first): prune the rest of the
                // scan instead of deduping candidates that cannot run.
                None => break,
            }
        }
        admitted
    }

    fn lock(&self) -> MutexGuard<'_, DecodeGateState> {
        // Poison recovery: a panicked decode must not wedge the gate
        // (and Drop impls must never panic).
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// One admitted decode job's place in the queue. Move it into the
/// background job and call [`Self::acquire`] there.
#[derive(Debug)]
pub struct DecodeAdmission {
    gate: DecodeGate,
    ticket: u64,
    acquired: bool,
}

impl DecodeAdmission {
    /// Block until this job's turn and a running slot is free, then
    /// return the permit to hold for the decode's duration. Starts
    /// are FIFO by admission ticket.
    pub fn acquire(mut self) -> DecodePermit {
        let mut state = self.gate.lock();
        loop {
            if state.waiting.iter().next() == Some(&self.ticket)
                && state.running < self.gate.inner.max_concurrent
            {
                state.waiting.remove(&self.ticket);
                state.running += 1;
                self.acquired = true;
                // The next ticket may also fit under the cap.
                self.gate.inner.ready.notify_all();
                return DecodePermit {
                    gate: self.gate.clone(),
                };
            }
            state = self
                .gate
                .inner
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

impl Drop for DecodeAdmission {
    fn drop(&mut self) {
        if self.acquired {
            return;
        }
        // Cancelled before starting: free the queue slot; the next
        // smallest waiting ticket is now at the head.
        let mut state = self.gate.lock();
        state.waiting.remove(&self.ticket);
        self.gate.inner.ready.notify_all();
    }
}

/// A running decode's slot; dropping it admits the next queued job.
#[derive(Debug)]
pub struct DecodePermit {
    gate: DecodeGate,
}

impl Drop for DecodePermit {
    fn drop(&mut self) {
        let mut state = self.gate.lock();
        state.running -= 1;
        self.gate.inner.ready.notify_all();
    }
}

impl ImageCache {
    /// Cache in `dir` (created if needed) with the hardened addon HTTP
    /// client and default limits (public-egress policy, no local http).
    pub fn new(dir: impl AsRef<Path>) -> Result<Self, ImageCacheError> {
        Self::with_config(dir, ImageCacheConfig::default())
    }

    /// Cache in `dir` with explicit limits. The HTTP client is always
    /// a hardened egress client built internally — public policy, or
    /// the explicit public-or-loopback artwork client when
    /// `allow_local_http` is opted into (T16-1: the client validates
    /// initial URLs against its scope itself). There is deliberately
    /// no `with_client` constructor, so an arbitrary caller-supplied
    /// client cannot skip the egress policy.
    pub fn with_config(
        dir: impl AsRef<Path>,
        config: ImageCacheConfig,
    ) -> Result<Self, ImageCacheError> {
        let client = if config.allow_local_http {
            lighthouse_addon::build_client_for_public_or_loopback_artwork()
        } else {
            lighthouse_addon::build_client_for(lighthouse_addon::TrustClass::Public)
        }
        .map_err(|e| ImageCacheError::Network(redact_text(&e.to_string())))?;
        Self::from_parts(dir, client, config)
    }

    fn from_parts(
        dir: impl AsRef<Path>,
        client: lighthouse_addon::AddonClient,
        config: ImageCacheConfig,
    ) -> Result<Self, ImageCacheError> {
        if config.max_image_bytes == 0 || config.max_total_bytes == 0 {
            return Err(ImageCacheError::InvalidConfig(
                "size limits must be non-zero".into(),
            ));
        }
        if config.max_image_bytes > config.max_total_bytes {
            return Err(ImageCacheError::InvalidConfig(
                "per-image cap must not exceed the total bound".into(),
            ));
        }
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            client,
            config,
            inflight: Mutex::new(HashMap::new()),
            download_gate: tokio::sync::Semaphore::new(Self::MAX_CONCURRENT_FETCHES),
            tracked_bytes: Mutex::new(None),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn config(&self) -> ImageCacheConfig {
        self.config
    }

    /// Fresh cached file for `url`, if present. A hit refreshes the
    /// file's mtime (its LRU timestamp). An expired, symlinked, or
    /// structurally invalid (truncated/corrupt/oversize) entry is
    /// removed and reported as a miss so `fetch` refetches it.
    pub fn cached_path(&self, url: &str) -> Option<PathBuf> {
        // One buffer for all three probes: swap the extension in
        // place instead of formatting a fresh path per extension.
        let mut path = self.dir.join(sha256_hex(url.as_bytes()));
        for ext in EXTENSIONS {
            path.set_extension(ext);
            // symlink_metadata: never follow a link planted at the
            // cache path to a file outside the cache directory.
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                // Unlink the link itself (its target is untouched);
                // the next fetch writes a regular file in its place.
                let _ = std::fs::remove_file(&path);
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            if self.is_expired(&meta) || !self.cached_file_valid(&path, ext, meta.len()) {
                if std::fs::remove_file(&path).is_ok() {
                    self.tracked_sub(meta.len());
                }
                continue;
            }
            // LRU touch, throttled: an open+set_modified per hit
            // dominated the hit path (measured ~18 µs/hit, most of
            // it the touch). Refresh at most once per minute (or
            // half the TTL when shorter): LRU order keeps minute
            // granularity and TTL-by-last-use slips by <1 minute
            // against a 30-day default. A future mtime is always
            // normalized back to now.
            let threshold = Duration::from_secs(60).min(self.config.ttl / 2);
            let stale_stamp = match meta.modified() {
                Ok(modified) => match modified.elapsed() {
                    Ok(age) => age >= threshold,
                    Err(_) => true,
                },
                Err(_) => false,
            };
            if stale_stamp {
                touch(&path);
            }
            return Some(path);
        }
        None
    }

    /// Structural revalidation of an on-disk entry from its head and
    /// tail bytes only (no full read on the hit path).
    fn cached_file_valid(&self, path: &Path, ext: &str, size: u64) -> bool {
        use std::io::{Read, Seek, SeekFrom};
        if size > self.config.max_image_bytes {
            return false;
        }
        let Ok(mut file) = std::fs::File::open(path) else {
            return false;
        };
        // The opened file must still be the regular file we stat'ed
        // (guards the common swap; a same-size regular-file swap by a
        // local process is outside this cache's threat model).
        match file.metadata() {
            Ok(meta) if meta.is_file() && meta.len() == size => {}
            _ => return false,
        }
        let mut head = [0u8; 16];
        let head_len = usize::try_from(size.min(16)).unwrap_or(16);
        if file.read_exact(&mut head[..head_len]).is_err() {
            return false;
        }
        let mut tail = [0u8; 12];
        let tail_len = usize::try_from(size.min(12)).unwrap_or(12);
        if file.seek(SeekFrom::Start(size - tail_len as u64)).is_err()
            || file.read_exact(&mut tail[..tail_len]).is_err()
        {
            return false;
        }
        image_structure_valid(ext, size, &head[..head_len], &tail[..tail_len])
    }

    /// Return the local path for `url`, downloading and caching it on a
    /// miss. Concurrent cold fetches of the same URL are coalesced
    /// (singleflight, T15-1): one leader downloads while the others
    /// wait on a per-URL gate, then re-check the cache and return the
    /// leader's file — N concurrent cold fetches cost one request.
    /// If the leader fails, a waiter that already waited fetches
    /// directly instead of queueing behind the other waiters, so the
    /// failure path is no worse than uncoalesced fetching and there
    /// is no serial-retry chain. Distinct URLs never block each other.
    pub async fn fetch(&self, url: &str) -> Result<PathBuf, ImageCacheError> {
        let parsed = validate_image_url(url, self.config.allow_local_http)?;
        if let Some(path) = self.cached_path(url) {
            return Ok(path);
        }
        let key = sha256_hex(url.as_bytes());
        let gate = {
            let mut inflight = self
                .inflight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Arc::clone(
                inflight
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        // Declared before the lock guard so the guard drops first.
        let flight = InflightFetch {
            cache: self,
            key,
            gate,
        };
        // Bound, not a tail expression: the lock guard borrows
        // `flight.gate`, and `flight`'s Drop needs it back (E0713).
        let result = match flight.gate.try_lock() {
            Ok(_leader) => {
                // A just-finished leader may have populated the cache
                // between our first check and acquiring the gate.
                if let Some(path) = self.cached_path(url) {
                    return Ok(path);
                }
                self.fetch_uncached(url, parsed).await
            }
            Err(_) => {
                let waited = flight.gate.lock().await;
                if let Some(path) = self.cached_path(url) {
                    return Ok(path);
                }
                // Leader failed (nothing cached): fetch directly
                // rather than holding the gate, so fellow waiters do
                // the same concurrently instead of retrying serially.
                drop(waited);
                self.fetch_uncached(url, parsed).await
            }
        };
        result
    }

    /// Download `url` (already validated as `parsed`) and publish it
    /// into the cache, enforcing the total bound afterwards. Callers
    /// go through [`Self::fetch`] for the cache check + singleflight.
    fn tracked_sub(&self, bytes: u64) {
        if let Ok(mut tracked) = self.tracked_bytes.lock() {
            if let Some(total) = tracked.as_mut() {
                *total = total.saturating_sub(bytes);
            }
        }
    }

    async fn fetch_uncached(&self, url: &str, parsed: Url) -> Result<PathBuf, ImageCacheError> {
        // Bound distinct-URL downloads (see `download_gate`).
        // Cancellation while queued simply drops the wait; the
        // singleflight leader gate is released by its RAII handle.
        let _permit = self
            .download_gate
            .acquire()
            .await
            .map_err(|_| ImageCacheError::Network("image download gate closed".into()))?;
        let mut response = self
            .client
            .get(parsed)
            .map_err(|e| ImageCacheError::InvalidUrl(redact_text(&e.to_string())))?
            // Prefer WebP where the CDN negotiates: typically
            // 25-35% smaller than JPEG at poster quality. The
            // response is still allowlist/structure validated.
            .header(reqwest::header::ACCEPT, "image/webp,image/jpeg,image/png")
            .send()
            .await
            .map_err(|e| ImageCacheError::Network(redact_text(&e.to_string())))?;
        if !response.status().is_success() {
            return Err(ImageCacheError::HttpStatus(response.status().as_u16()));
        }
        // Final URL after redirects must still satisfy the scheme rule
        // (defense in depth if a caller supplied a lax client).
        validate_image_url(response.url().as_str(), self.config.allow_local_http)?;
        // Borrowed, not cloned: the extension is 'static and the
        // error branch below runs before the body stream starts.
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let ext = extension_for_content_type(content_type).ok_or_else(|| {
            // S6: server-controlled header — store it redacted and
            // bounded, never verbatim.
            ImageCacheError::UnsupportedContentType(if content_type.is_empty() {
                "<missing>".into()
            } else {
                redact_text(&content_type.chars().take(128).collect::<String>())
            })
        })?;
        if response
            .content_length()
            .is_some_and(|len| len > self.config.max_image_bytes)
        {
            return Err(ImageCacheError::TooLarge {
                limit: self.config.max_image_bytes,
            });
        }
        let capacity = response
            .content_length()
            .map_or(0, |len| len.min(self.config.max_image_bytes) as usize);
        let mut body: Vec<u8> = Vec::with_capacity(capacity);
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| ImageCacheError::Network(redact_text(&e.to_string())))?
        {
            if body.len() as u64 + chunk.len() as u64 > self.config.max_image_bytes {
                return Err(ImageCacheError::TooLarge {
                    limit: self.config.max_image_bytes,
                });
            }
            body.extend_from_slice(&chunk);
        }
        if !is_complete_image(ext, &body) {
            return Err(ImageCacheError::InvalidImage(ext));
        }
        // Declared-dimension cap (decode bomb guard): only a
        // parseable header can convict; unparseable headers fall
        // through to the decoder's own limits as before.
        if let Some((width, height)) = image_dimensions(ext, &body) {
            if width > Self::MAX_IMAGE_DIMENSION
                || height > Self::MAX_IMAGE_DIMENSION
                || u64::from(width) * u64::from(height) > Self::MAX_IMAGE_PIXELS
            {
                return Err(ImageCacheError::InvalidImage(ext));
            }
        }

        let mut final_path = self.dir.join(sha256_hex(url.as_bytes()));
        // Bytes this write replaces, for the tracked total.
        let mut replaced: u64 = 0;
        // Remove a stale entry under a different extension for this URL.
        for other in EXTENSIONS.iter().filter(|e| **e != ext) {
            final_path.set_extension(other);
            if let Ok(meta) = std::fs::symlink_metadata(&final_path) {
                if meta.is_file() && std::fs::remove_file(&final_path).is_ok() {
                    replaced = replaced.saturating_add(meta.len());
                }
            }
        }
        final_path.set_extension(ext);
        if let Ok(meta) = std::fs::symlink_metadata(&final_path) {
            if meta.is_file() {
                replaced = replaced.saturating_add(meta.len());
            }
        }
        write_atomically(&self.dir, &final_path, &body)?;
        // Enforce the total bound, never evicting the file just
        // written — but only scan the directory when the tracked
        // total is unknown or over bound (see `tracked_bytes`).
        let over_bound = {
            let mut tracked = self
                .tracked_bytes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match tracked.as_mut() {
                Some(total) => {
                    *total = total
                        .saturating_sub(replaced)
                        .saturating_add(body.len() as u64);
                    *total > self.config.max_total_bytes
                }
                None => true,
            }
        };
        if over_bound {
            self.prune_inner(Some(&final_path))?;
        }
        Ok(final_path)
    }

    /// Remove expired entries, then evict least-recently-used entries
    /// until the total size is within bounds.
    pub fn prune(&self) -> Result<PruneReport, ImageCacheError> {
        self.prune_inner(None)
    }

    pub fn stats(&self) -> Result<ImageCacheStats, ImageCacheError> {
        // Fold the directory stream directly: counting/summing
        // needs no collected Vec (and never a sort).
        let mut stats = ImageCacheStats::default();
        for entry in self.entry_iter()? {
            let entry = entry?;
            stats.files += 1;
            stats.total_bytes += entry.size;
        }
        Ok(stats)
    }

    /// Delete every cached image.
    pub fn clear(&self) -> Result<usize, ImageCacheError> {
        let mut removed = 0;
        for entry in self.entries()? {
            if let Err(err) = std::fs::remove_file(&entry.path) {
                // Partial clear: the tracked total is no longer
                // trustworthy; force a rescan on the next download.
                if let Ok(mut tracked) = self.tracked_bytes.lock() {
                    *tracked = None;
                }
                return Err(err.into());
            }
            removed += 1;
        }
        if let Ok(mut tracked) = self.tracked_bytes.lock() {
            *tracked = Some(0);
        }
        Ok(removed)
    }

    fn is_expired(&self, meta: &std::fs::Metadata) -> bool {
        /// Clock-skew allowance: an mtime slightly ahead of now is
        /// fresh (and `cached_path` touches it back to now); further
        /// ahead than this it is not a plausible last-use stamp, so
        /// the entry counts as expired instead of never expiring.
        const FUTURE_SKEW_ALLOWANCE: Duration = Duration::from_secs(5 * 60);
        match meta.modified() {
            Ok(modified) => match modified.elapsed() {
                Ok(age) => age >= self.config.ttl,
                // elapsed() errors exactly when mtime is in the future.
                Err(err) => err.duration() > FUTURE_SKEW_ALLOWANCE,
            },
            Err(_) => true,
        }
    }

    fn entries(&self) -> Result<Vec<CacheEntry>, ImageCacheError> {
        self.entry_iter()?.collect()
    }

    /// Cache-owned entries as a stream, so callers that only fold
    /// (`stats`) never materialise a Vec. Directory read errors
    /// still propagate as items, exactly as the collecting version.
    fn entry_iter(
        &self,
    ) -> Result<impl Iterator<Item = Result<CacheEntry, ImageCacheError>> + '_, ImageCacheError>
    {
        Ok(std::fs::read_dir(&self.dir)?.filter_map(|item| {
            let path = match item {
                Ok(item) => item.path(),
                Err(err) => return Some(Err(err.into())),
            };
            if !is_cache_owned_name(&path) {
                return None; // temp files / foreign files are not ours to manage
            }
            // symlink_metadata: a symlink with a cache-shaped name is
            // not ours — never counted, pruned, or cleared (and its
            // target's size/mtime never enter the accounting).
            let meta = std::fs::symlink_metadata(&path).ok()?; // vanished since read_dir
            (meta.is_file() && !meta.file_type().is_symlink()).then(|| {
                Ok(CacheEntry {
                    path,
                    size: meta.len(),
                    modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    expired: self.is_expired(&meta),
                })
            })
        }))
    }

    fn prune_inner(&self, keep: Option<&Path>) -> Result<PruneReport, ImageCacheError> {
        let mut report = PruneReport::default();
        let mut live: Vec<CacheEntry> = Vec::new();
        for entry in self.entries()? {
            if entry.expired && Some(entry.path.as_path()) != keep {
                std::fs::remove_file(&entry.path)?;
                report.removed_expired += 1;
            } else {
                live.push(entry);
            }
        }
        let mut total: u64 = live.iter().map(|e| e.size).sum();
        if total > self.config.max_total_bytes {
            // Oldest (least recently used) first; ties are arbitrary,
            // so the in-place unstable sort suffices. This is the
            // only sort in the file and it runs only when over
            // budget — never on a lookup path.
            live.sort_unstable_by_key(|e| e.modified);
            // Compact survivors in place (no second Vec); `total`
            // tracks the surviving sum, so the report needs no
            // re-sum pass. A failed removal keeps its entry counted
            // and is reported after the pass, not mid-eviction.
            let mut first_err: Option<std::io::Error> = None;
            let mut write = 0;
            for read in 0..live.len() {
                if total > self.config.max_total_bytes && Some(live[read].path.as_path()) != keep {
                    match std::fs::remove_file(&live[read].path) {
                        Ok(()) => {
                            total -= live[read].size;
                            report.removed_evicted += 1;
                            continue;
                        }
                        Err(err) => {
                            first_err.get_or_insert(err);
                        }
                    }
                }
                live.swap(write, read);
                write += 1;
            }
            live.truncate(write);
            if let Some(err) = first_err {
                return Err(err.into());
            }
        }
        report.stats = ImageCacheStats {
            files: live.len(),
            total_bytes: total,
        };
        // A full scan just ran: resync the tracked total.
        if let Ok(mut tracked) = self.tracked_bytes.lock() {
            *tracked = Some(total);
        }
        Ok(report)
    }
}

struct CacheEntry {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    expired: bool,
}

fn touch(path: &Path) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// Cache-owned filename: exactly the `sha256_hex` stem (64 lowercase
/// hex chars) plus a known image extension. Anything else in the
/// directory — a user's `family-photo.jpg`, temp files, uppercase or
/// short stems — is foreign and must never be counted or deleted.
fn is_cache_owned_name(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    stem.len() == 64
        && stem
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && EXTENSIONS.contains(&ext)
}

fn write_atomically(dir: &Path, final_path: &Path, body: &[u8]) -> Result<(), ImageCacheError> {
    use std::io::Write;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stem = final_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("image");
    // create_new (O_EXCL): a symlink or file planted at the temp path
    // is never followed/truncated — that attempt fails and the next
    // unique name is tried. The rename then replaces whatever sits at
    // the final path (including a planted symlink) atomically.
    let mut last_err = None;
    for _ in 0..16 {
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".tmp-{stem}-{}-{unique}", std::process::id()));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        // No fsync: a crash-torn entry fails hit revalidation and is
        // refetched, so durability sync would only slow the cache.
        let result = file.write_all(body).and_then(|()| {
            drop(file);
            std::fs::rename(&tmp, final_path)
        });
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        return Ok(result?);
    }
    Err(last_err
        .unwrap_or_else(|| std::io::Error::from(std::io::ErrorKind::AlreadyExists))
        .into())
}

/// Public-egress validation for addon-supplied artwork URLs: the
/// `lighthouse-addon` egress policy via `validate_addon_supplied_url`
/// with no confirmed-local base (i.e. [`lighthouse_addon::TrustClass::Public`])
/// (`https` on port 443, globally routable host, no credentials;
/// private/loopback/link-local literals and local-use hostnames
/// refused pre-DNS, resolved addresses filtered by the client's
/// resolver). `allow_local_http` (explicit opt-in, tests/dev only)
/// additionally permits `http`/`https` to loopback hosts on any port,
/// and nothing else — LAN literals stay refused even then.
fn validate_image_url(raw: &str, allow_local_http: bool) -> Result<Url, ImageCacheError> {
    let url = lighthouse_addon::validate_addon_supplied_url(raw.trim(), None);
    match url {
        Ok(url) => Ok(url),
        Err(public_error) => {
            if allow_local_http {
                if let Ok(parsed) = Url::parse(raw.trim()) {
                    let loopback = match parsed.host() {
                        Some(Host::Ipv4(ip)) => ip.is_loopback(),
                        Some(Host::Ipv6(ip)) => ip.is_loopback(),
                        Some(Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
                        None => false,
                    };
                    if loopback
                        && matches!(parsed.scheme(), "http" | "https")
                        && parsed.username().is_empty()
                        && parsed.password().is_none()
                    {
                        return Ok(parsed);
                    }
                }
            }
            Err(ImageCacheError::InvalidUrl(redact_text(
                &public_error.to_string(),
            )))
        }
    }
}

fn extension_for_content_type(content_type: &str) -> Option<&'static str> {
    // Case-insensitive compare in place; lowercasing the header
    // allocated a String on every fetch for three literal checks.
    let essence = content_type.split(';').next().unwrap_or("").trim();
    if essence.eq_ignore_ascii_case("image/jpeg") {
        Some("jpg")
    } else if essence.eq_ignore_ascii_case("image/png") {
        Some("png")
    } else if essence.eq_ignore_ascii_case("image/webp") {
        Some("webp")
    } else {
        None
    }
}

/// Whole-body structural check for a freshly downloaded payload.
fn is_complete_image(ext: &str, body: &[u8]) -> bool {
    let head = &body[..body.len().min(16)];
    let tail = &body[body.len().saturating_sub(12)..];
    image_structure_valid(ext, body.len() as u64, head, tail)
}

/// Magic + minimum length + trailer, from head/tail slices so the
/// cache-hit path need not read the whole file. This is not decoding
/// (that stays in the UI layer); it rejects the truncated/corrupt
/// shapes a magic-only check cached forever: a 3-byte "JPEG", a PNG
/// with no IEND, a WebP whose RIFF size disagrees with its length.
/// Minimums sit well below any real poster (smallest valid files are
/// tens of bytes larger) and well above a bare magic prefix.
fn image_structure_valid(ext: &str, size: u64, head: &[u8], tail: &[u8]) -> bool {
    match ext {
        // SOI + a marker, EOI as the final two bytes.
        "jpg" => {
            size >= 16 && head.starts_with(&[0xFF, 0xD8, 0xFF]) && tail.ends_with(&[0xFF, 0xD9])
        }
        // Signature, IHDR as the first chunk, IEND chunk (length,
        // type, CRC) as the final twelve bytes.
        "png" => {
            const IEND: [u8; 12] = [
                0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
            ];
            size >= 45
                && head.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
                && head.get(12..16) == Some(b"IHDR".as_slice())
                && tail.ends_with(&IEND)
        }
        // RIFF/WEBP, a VP8-family first chunk, and the RIFF size
        // field accounting for the whole file (one pad byte allowed).
        "webp" => {
            if size < 21 || head.len() < 16 {
                return false;
            }
            let riff_size = u64::from(u32::from_le_bytes([head[4], head[5], head[6], head[7]]));
            &head[0..4] == b"RIFF"
                && &head[8..12] == b"WEBP"
                && matches!(&head[12..16], b"VP8 " | b"VP8L" | b"VP8X")
                && (riff_size + 8 == size || riff_size + 9 == size)
        }
        _ => false,
    }
}

/// SHA-256 (FIPS 180-4), hand-rolled to avoid a new dependency for one
/// hash. Only used to name cache files; verified against the standard
/// test vectors in this module's tests. Allocation-light because it
/// runs on every cache lookup (F5): full blocks compress in place
/// from the input, only the padded tail touches a stack buffer, and
/// hex encoding writes into one pre-sized String — no padded copy of
/// the input and no per-word `format!`.
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    // Full blocks compress directly from `data`; the final partial
    // block (0..64 bytes) is padded in a stack buffer — one block
    // when the tail leaves room for 0x80 + length, two otherwise.
    let full_len = data.len() - data.len() % 64;
    let tail = &data[full_len..];
    let padded_len = if tail.len() < 56 { 64 } else { 128 };
    let mut padded = [0u8; 128];
    padded[..tail.len()].copy_from_slice(tail);
    padded[tail.len()] = 0x80;
    let bit_len = (data.len() as u64).wrapping_mul(8);
    padded[padded_len - 8..padded_len].copy_from_slice(&bit_len.to_be_bytes());

    for block in data[..full_len]
        .chunks_exact(64)
        .chain(padded[..padded_len].chunks_exact(64))
    {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, value) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(value);
        }
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for word in h {
        for shift in (0..8).rev() {
            out.push(HEX[((word >> (shift * 4)) & 0xF) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FixtureResponse, FixtureServer};

    /// Structurally complete (magic + trailer) fake JPEG of `len` bytes.
    fn complete_jpeg(len: usize) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0];
        v.resize(len.max(16) - 2, 0xAB);
        v.extend_from_slice(&[0xFF, 0xD9]);
        v
    }

    /// Structurally complete (signature + IHDR + IEND) fake PNG.
    fn complete_png(len: usize) -> Vec<u8> {
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        v.extend_from_slice(&[0, 0, 0, 13]);
        v.extend_from_slice(b"IHDR");
        // Declared 500x750: filler bytes here would declare a
        // dimension bomb and the cache now refuses those.
        v.extend_from_slice(&500u32.to_be_bytes());
        v.extend_from_slice(&750u32.to_be_bytes());
        v.resize(len.max(45) - 12, 0xCD);
        v.extend_from_slice(&[
            0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
        ]);
        v
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cinema-image-cache-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn set_mtime(path: &Path, when: SystemTime) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    #[test]
    fn s6_image_cache_error_debug_display_redact_echoed_secrets() {
        const TOKEN: &str = "SECRETTOKEN1234567890";
        let errors = [
            ImageCacheError::UnsupportedContentType(format!(
                "text/html; x={TOKEN} https://cdn.example.org/{TOKEN}/p.jpg"
            )),
            ImageCacheError::InvalidUrl(format!("https://{TOKEN}.cdn.example.org/{TOKEN}/p.jpg")),
            ImageCacheError::Network(format!("dial {TOKEN}.cdn.example.org failed")),
            ImageCacheError::InvalidConfig(TOKEN.to_owned()),
        ];
        for err in &errors {
            for rendered in [format!("{err}"), format!("{err:?}")] {
                assert!(
                    !rendered
                        .to_ascii_lowercase()
                        .contains(&TOKEN.to_ascii_lowercase()),
                    "ImageCacheError leaked secret: {rendered}"
                );
            }
        }
    }

    /// F1: a decode batch must never exceed what the poster budget
    /// can hold resident at that tier, or the batch evicts its own
    /// decodes before they can paint (the old flat cap was 120).
    #[test]
    fn poster_decode_batch_caps_compose_with_resident_capacity() {
        let tiers = [
            (
                ImageCache::POSTER_COMPACT_ENTRY_BYTES,
                ImageCache::POSTER_COMPACT_DECODE_BATCH_CAP,
                95,
            ),
            (
                ImageCache::POSTER_STANDARD_ENTRY_BYTES,
                ImageCache::POSTER_STANDARD_DECODE_BATCH_CAP,
                74,
            ),
            (
                ImageCache::POSTER_LARGE_ENTRY_BYTES,
                ImageCache::POSTER_LARGE_DECODE_BATCH_CAP,
                61,
            ),
            (
                ImageCache::DETAIL_POSTER_ENTRY_BYTES,
                ImageCache::DETAIL_POSTER_DECODE_BATCH_CAP,
                38,
            ),
        ];
        for (entry, cap, expected) in tiers {
            assert_eq!(cap, expected);
            const { assert!(ImageCache::POSTER_COMPACT_DECODE_BATCH_CAP < 120) };
            assert_eq!(
                cap,
                ImageCache::resident_capacity(ImageCache::POSTER_DECODED_BUDGET_BYTES, entry)
            );
            assert!(cap * entry <= ImageCache::POSTER_DECODED_BUDGET_BYTES);
            assert!((cap + 1) * entry > ImageCache::POSTER_DECODED_BUDGET_BYTES);
        }
    }

    /// F1: already-resident/pinned bytes shrink the batch; the cap
    /// is not just the empty-cache capacity.
    #[test]
    fn decode_batch_cap_subtracts_reserved_bytes() {
        let budget = ImageCache::POSTER_DECODED_BUDGET_BYTES;
        let entry = ImageCache::POSTER_STANDARD_ENTRY_BYTES;
        // Room for exactly 10 more standard posters.
        assert_eq!(
            ImageCache::decode_batch_cap(budget, entry, budget - 10 * entry, 120),
            10
        );
        // A smaller request wins; a full/over-full cache admits none.
        assert_eq!(ImageCache::decode_batch_cap(budget, entry, 0, 5), 5);
        assert_eq!(ImageCache::decode_batch_cap(budget, entry, budget, 120), 0);
        assert_eq!(
            ImageCache::decode_batch_cap(budget, entry, usize::MAX, 120),
            0
        );
        // Degenerate entry size admits none rather than dividing by 0.
        assert_eq!(ImageCache::decode_batch_cap(budget, 0, 0, 120), 0);
        assert_eq!(ImageCache::resident_capacity(budget, 0), 0);
    }

    /// F2: hero candidates and pinned Continue Watching stills share
    /// one backdrop budget; neither cap may be sized in isolation.
    #[test]
    fn backdrop_hero_and_cw_caps_compose() {
        // Crossfade needs 2; the old candidate cap of 4 cannot fit.
        assert_eq!(ImageCache::MAX_HERO_CANDIDATES, 2);
        const {
            assert!(
                ImageCache::MAX_HERO_CANDIDATES * ImageCache::HERO_ENTRY_BYTES
                    <= ImageCache::BACKDROP_DECODED_BUDGET_BYTES
            );
            assert!(4 * ImageCache::HERO_ENTRY_BYTES > ImageCache::BACKDROP_DECODED_BUDGET_BYTES);
        }

        // A full 24-entry CW spine, and even the 20 rendered tiles,
        // leave no room for one hero; 18 stills leave room for one,
        // 9 leave room for the crossfade pair.
        assert_eq!(ImageCache::max_hero_candidates_beside_cw(24, 0), 0);
        assert_eq!(ImageCache::max_hero_candidates_beside_cw(20, 0), 0);
        assert_eq!(ImageCache::max_hero_candidates_beside_cw(18, 0), 1);
        assert_eq!(ImageCache::max_hero_candidates_beside_cw(9, 0), 2);
        // Capped at the crossfade pair even with an empty spine.
        assert_eq!(ImageCache::max_hero_candidates_beside_cw(0, 0), 2);

        assert_eq!(ImageCache::max_cw_stills_beside_heroes(1, 0), 18);
        assert_eq!(ImageCache::max_cw_stills_beside_heroes(2, 0), 9);
        assert_eq!(
            ImageCache::CW_STILLS_BESIDE_ONE_HERO,
            ImageCache::max_cw_stills_beside_heroes(1, 0)
        );
        assert_eq!(
            ImageCache::CW_STILLS_BESIDE_HERO_CROSSFADE,
            ImageCache::max_cw_stills_beside_heroes(2, 0)
        );

        assert!(!ImageCache::backdrop_plan_fits(20, 1, 0));
        assert!(ImageCache::backdrop_plan_fits(18, 1, 0));
        assert!(ImageCache::backdrop_plan_fits(9, 2, 0));
        assert!(!ImageCache::backdrop_plan_fits(10, 2, 0));
        // A detail backdrop counts against the same budget.
        assert!(!ImageCache::backdrop_plan_fits(18, 1, 1));
        // Hostile counts saturate instead of overflowing/panicking.
        assert!(!ImageCache::backdrop_plan_fits(
            usize::MAX,
            usize::MAX,
            usize::MAX
        ));
        assert_eq!(ImageCache::max_hero_candidates_beside_cw(usize::MAX, 0), 0);
    }

    #[test]
    fn episode_decode_batch_cap_composes() {
        assert_eq!(ImageCache::EPISODE_DECODE_BATCH_CAP, 36);
        const {
            assert!(
                ImageCache::EPISODE_DECODE_BATCH_CAP * ImageCache::EPISODE_ENTRY_BYTES
                    <= ImageCache::EPISODE_DECODED_BUDGET_BYTES
            );
            assert!(
                (ImageCache::EPISODE_DECODE_BATCH_CAP + 1) * ImageCache::EPISODE_ENTRY_BYTES
                    > ImageCache::EPISODE_DECODED_BUDGET_BYTES
            );
        }
    }

    /// F4: decode concurrency and the admitted-job queue are both
    /// bounded by one shared gate; excess jobs are rejected at
    /// admission time (caller leaves them unclaimed for the next
    /// trigger) instead of spawning unbounded background work.
    #[test]
    fn decode_gate_default_caps_bound_admission() {
        assert_eq!(ImageCache::MAX_CONCURRENT_DECODES, 4);
        // Queue holds more than the largest legitimate single batch
        // (95 compact posters) but is finite.
        const {
            assert!(ImageCache::MAX_QUEUED_DECODES > ImageCache::POSTER_COMPACT_DECODE_BATCH_CAP);
        }
        let gate = ImageCache::decode_gate();
        assert_eq!(gate.max_concurrent(), ImageCache::MAX_CONCURRENT_DECODES);
        assert_eq!(gate.max_queued(), ImageCache::MAX_QUEUED_DECODES);
        let admitted: Vec<_> = (0..ImageCache::MAX_CONCURRENT_DECODES
            + ImageCache::MAX_QUEUED_DECODES)
            .map(|_| gate.try_admit().expect("within admission cap"))
            .collect();
        assert!(gate.try_admit().is_none(), "queue cap rejects excess");
        assert_eq!(
            gate.queued(),
            ImageCache::MAX_CONCURRENT_DECODES + ImageCache::MAX_QUEUED_DECODES
        );
        drop(admitted);
        assert_eq!(gate.queued(), 0);
        assert!(gate.try_admit().is_some(), "dropped admissions free slots");
    }

    /// F4: at most `max_concurrent` permits are ever live at once,
    /// however many admitted jobs contend for them.
    #[test]
    fn decode_gate_caps_live_permits_under_contention() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        let gate = DecodeGate::new(3, 64);
        let live = std::sync::Arc::new(AtomicUsize::new(0));
        let peak = std::sync::Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..24)
            .map(|_| {
                let gate = gate.clone();
                let live = live.clone();
                let peak = peak.clone();
                std::thread::spawn(move || {
                    let _permit = gate.try_admit().expect("admitted").acquire();
                    let now = live.fetch_add(1, AtomicOrdering::SeqCst) + 1;
                    peak.fetch_max(now, AtomicOrdering::SeqCst);
                    std::thread::sleep(Duration::from_millis(5));
                    live.fetch_sub(1, AtomicOrdering::SeqCst);
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert!(peak.load(AtomicOrdering::SeqCst) <= 3, "peak {peak:?}");
        assert_eq!(gate.running(), 0);
        assert_eq!(gate.queued(), 0);
    }

    /// F4: admission order is the decode start order (a detail/hero
    /// job admitted first is not starved behind a grid batch), and
    /// dropping a queued admission neither blocks the queue behind
    /// it nor leaks its slot.
    #[test]
    fn decode_gate_fifo_and_cancelled_admission_unblocks_queue() {
        let gate = DecodeGate::new(1, 2);
        let first = gate.try_admit().unwrap().acquire();
        let cancelled = gate.try_admit().unwrap();
        let second = gate.try_admit().unwrap();
        assert!(gate.try_admit().is_none(), "1 running + 2 queued is full");
        drop(cancelled);
        let third = gate.try_admit().expect("cancelled slot is reusable");
        assert_eq!(gate.running(), 1);
        assert_eq!(gate.queued(), 2);

        let (tx, rx) = std::sync::mpsc::channel();
        for (name, admission) in [("third", third), ("second", second)] {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let permit = admission.acquire();
                tx.send(name).unwrap();
                drop(permit);
            });
        }
        drop(tx);
        // Nothing starts while the first permit is held.
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
        drop(first);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), "second");
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), "third");
        // Both threads end before the count: the permit is given back after sending.
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_err());
        assert_eq!(gate.running(), 0);
        assert_eq!(gate.queued(), 0);
    }

    /// Degenerate caps clamp to a usable gate instead of deadlocking
    /// every decode forever.
    #[test]
    fn decode_gate_zero_caps_clamp() {
        let gate = DecodeGate::new(0, 0);
        assert_eq!(gate.max_concurrent(), 1);
        let _permit = gate.try_admit().expect("one job admitted").acquire();
        assert!(gate.try_admit().is_none());
    }

    /// Consumption constants the app reads instead of local literals
    /// (120-poster batch, 4 hero candidates, 24 pinned stills): every
    /// pipeline batch fits one empty shared gate, and the pin cap is
    /// exactly what leaves room for the hero crossfade (F1/F2/F4).
    #[test]
    fn decode_consumption_caps_compose_with_gate_and_budgets() {
        assert_eq!(
            ImageCache::MAX_ADMITTED_DECODES,
            ImageCache::MAX_CONCURRENT_DECODES + ImageCache::MAX_QUEUED_DECODES
        );
        assert_eq!(ImageCache::MAX_ADMITTED_DECODES, 132);
        assert_eq!(
            ImageCache::CW_PIN_CAP,
            ImageCache::CW_STILLS_BESIDE_HERO_CROSSFADE
        );
        assert_eq!(ImageCache::CW_PIN_CAP, 9);
        assert!(ImageCache::backdrop_plan_fits(
            ImageCache::CW_PIN_CAP,
            ImageCache::MAX_HERO_CANDIDATES,
            0
        ));
        assert!(!ImageCache::backdrop_plan_fits(
            ImageCache::CW_PIN_CAP + 1,
            ImageCache::MAX_HERO_CANDIDATES,
            0
        ));
        // CW spine + hero crossfade, or spine + one hero + detail
        // backdrop: either composition is the same batch bound.
        assert_eq!(ImageCache::BACKDROP_DECODE_BATCH_CAP, 11);
        assert_eq!(
            ImageCache::BACKDROP_DECODE_BATCH_CAP,
            ImageCache::CW_PIN_CAP + ImageCache::MAX_HERO_CANDIDATES
        );
        assert_eq!(
            ImageCache::BACKDROP_DECODE_BATCH_CAP,
            ImageCache::CW_PIN_CAP
                + ImageCache::max_hero_candidates_beside_cw(ImageCache::CW_PIN_CAP, 1)
                + 1
        );
        assert_eq!(
            ImageCache::MAX_DECODE_BATCH_CAP,
            ImageCache::POSTER_COMPACT_DECODE_BATCH_CAP
        );
        for cap in [
            ImageCache::POSTER_COMPACT_DECODE_BATCH_CAP,
            ImageCache::POSTER_STANDARD_DECODE_BATCH_CAP,
            ImageCache::POSTER_LARGE_DECODE_BATCH_CAP,
            ImageCache::DETAIL_POSTER_DECODE_BATCH_CAP,
            ImageCache::BACKDROP_DECODE_BATCH_CAP,
            ImageCache::EPISODE_DECODE_BATCH_CAP,
        ] {
            assert!(cap <= ImageCache::MAX_DECODE_BATCH_CAP);
            assert!(cap <= ImageCache::MAX_ADMITTED_DECODES);
        }
    }

    /// The batch wrapper dedups first-wins (priority order kept) and
    /// prunes the scan: once `cap` unique jobs are admitted it does
    /// not pull another candidate from an unbounded source.
    #[test]
    fn try_admit_batch_dedups_and_prunes_scan() {
        use std::cell::Cell;
        let gate = ImageCache::decode_gate();
        let pulls = Cell::new(0usize);
        let candidates = ["a", "b", "a", "c", "d", "e"].into_iter().inspect(|_| {
            pulls.set(pulls.get() + 1);
        });
        let admitted = gate.try_admit_batch(candidates, 3);
        let keys: Vec<_> = admitted.iter().map(|(key, _)| *key).collect();
        assert_eq!(keys, ["a", "b", "c"]);
        assert_eq!(pulls.get(), 4, "scan stops at the cap, d/e never pulled");
        assert_eq!(gate.queued(), 3);
        assert_eq!(
            gate.remaining_admission_capacity(),
            ImageCache::MAX_ADMITTED_DECODES - 3
        );
        drop(admitted);
        assert_eq!(gate.queued(), 0);
        assert_eq!(
            gate.remaining_admission_capacity(),
            ImageCache::MAX_ADMITTED_DECODES
        );
    }

    /// A full gate prunes the batch mid-scan (excess stays unclaimed
    /// for the next trigger), duplicates never consume a slot, and a
    /// zero/huge cap is clamped to the gate's admission bound.
    #[test]
    fn try_admit_batch_bounds_full_gate_and_caps() {
        use std::cell::Cell;
        let gate = DecodeGate::new(1, 1);
        let pulls = Cell::new(0usize);
        let candidates = ["x", "x", "y", "z", "w"].into_iter().inspect(|_| {
            pulls.set(pulls.get() + 1);
        });
        let admitted = gate.try_admit_batch(candidates, 10);
        let keys: Vec<_> = admitted.iter().map(|(key, _)| *key).collect();
        assert_eq!(keys, ["x", "y"], "duplicate x consumed no slot");
        // Cap clamped to the 2 remaining slots, so the scan prunes
        // before even pulling a candidate the gate would reject.
        assert_eq!(pulls.get(), 3, "clamped cap prunes the rest");
        assert_eq!(gate.remaining_admission_capacity(), 0);
        assert!(gate.try_admit_batch(["q"], 10).is_empty());
        drop(admitted);

        let pulls = Cell::new(0usize);
        let none = gate.try_admit_batch(
            ["a", "b"]
                .into_iter()
                .inspect(|_| pulls.set(pulls.get() + 1)),
            0,
        );
        assert!(none.is_empty());
        assert_eq!(pulls.get(), 0, "zero cap pulls nothing");

        let gate = ImageCache::decode_gate();
        let admitted = gate.try_admit_batch(0..10_000usize, usize::MAX);
        assert_eq!(admitted.len(), ImageCache::MAX_ADMITTED_DECODES);
        assert!(gate.try_admit().is_none());
    }

    /// F5: the allocation-free content-type match stays
    /// case-insensitive and parameter-tolerant.
    #[test]
    fn extension_for_content_type_case_and_params() {
        assert_eq!(extension_for_content_type("image/jpeg"), Some("jpg"));
        assert_eq!(
            extension_for_content_type("IMAGE/JPEG; charset=binary"),
            Some("jpg")
        );
        assert_eq!(extension_for_content_type(" image/Png "), Some("png"));
        assert_eq!(extension_for_content_type("image/webp;x=1"), Some("webp"));
        assert_eq!(extension_for_content_type("image/gif"), None);
        assert_eq!(extension_for_content_type(""), None);
    }

    #[test]
    fn sha256_matches_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(&[b'a'; 1_000_000]),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
        // Padding boundaries (55/56/64/65 and the two-block edge):
        // the in-place block walk must not drift from the padded-copy
        // implementation it replaced.
        for (len, expected) in [
            (
                55,
                "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318",
            ),
            (
                56,
                "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a",
            ),
            (
                63,
                "7d3e74a05d7db15bce4ad9ec0658ea98e3f06eeecf16b4c6fff2da457ddc2f34",
            ),
            (
                64,
                "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb",
            ),
            (
                65,
                "635361c48bb9eab14198e76ea8ab7f1a41685d6ad62aa9146d301d4f17eb0ae0",
            ),
            (
                119,
                "31eba51c313a5c08226adf18d4a359cfdfd8d2e816b13f4af952f7ea6584dcfb",
            ),
            (
                120,
                "2f3d335432c70b580af0e8e1b3674a7c020d683aa5f73aaaedfdc55af904c21c",
            ),
            (
                128,
                "6836cf13bac400e9105071cd6af47084dfacad4e5e302c94bfed24e013afb73e",
            ),
        ] {
            assert_eq!(sha256_hex(&vec![b'a'; len]), expected, "len {len}");
        }
    }

    #[test]
    fn complete_image_structure_table() {
        assert!(is_complete_image("jpg", &complete_jpeg(100)));
        assert!(!is_complete_image("jpg", &[0xFF, 0xD8, 0xFF]));
        // Truncated: magic prefix, no EOI.
        assert!(!is_complete_image("jpg", &complete_jpeg(100)[..50]));
        assert!(is_complete_image("png", &complete_png(100)));
        assert!(!is_complete_image(
            "png",
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
        ));
        assert!(!is_complete_image("png", &complete_png(100)[..60]));
        // WebP: RIFF size must account for the body.
        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&32u32.to_le_bytes()); // 40-byte file
        webp.extend_from_slice(b"WEBPVP8L");
        webp.resize(40, 0);
        assert!(is_complete_image("webp", &webp));
        assert!(!is_complete_image("webp", &webp[..30]), "truncated webp");
        let mut lying = webp.clone();
        lying[4] = 8;
        assert!(!is_complete_image("webp", &lying), "riff size lies");
    }

    #[test]
    fn cache_owned_name_table() {
        let stem = "a".repeat(64);
        assert!(is_cache_owned_name(Path::new(&format!("{stem}.jpg"))));
        assert!(is_cache_owned_name(Path::new(&format!("{stem}.webp"))));
        for foreign in [
            "family-photo.jpg".to_owned(),
            format!("{}.jpg", "a".repeat(63)),
            format!("{}.jpg", "A".repeat(64)),
            format!("{}.gif", "a".repeat(64)),
            format!("{}.jpg", "g".repeat(64)),
            ".tmp-abc-1-2".to_owned(),
        ] {
            assert!(!is_cache_owned_name(Path::new(&foreign)), "{foreign}");
        }
    }

    #[tokio::test]
    async fn fetch_caches_and_validates() {
        let server = FixtureServer::start().await;
        // Fixture images are magic-only; serve structurally complete
        // bodies so they pass the trailer check.
        server.set_route(
            "/img/poster.jpg",
            FixtureResponse::bytes("image/jpeg", complete_jpeg(2048)),
        );
        server.set_route(
            "/img/backdrop.png",
            FixtureResponse::bytes("image/png; charset=binary", complete_png(1024)),
        );
        let dir = temp_dir("fetch");
        // Fixture server is loopback http: explicit local allowance.
        let cache = ImageCache::with_config(
            &dir,
            ImageCacheConfig {
                allow_local_http: true,
                ..ImageCacheConfig::default()
            },
        )
        .unwrap();

        let url = server.url("/img/poster.jpg");
        let path = cache.fetch(&url).await.unwrap();
        assert!(path.exists());
        assert_eq!(path.extension().unwrap(), "jpg");
        // Hashed filename: the URL never appears on disk.
        assert!(!path.to_string_lossy().contains("poster"));
        assert_eq!(std::fs::read(&path).unwrap().len(), 2048);

        // Second fetch is a cache hit: no new request.
        let again = cache.fetch(&url).await.unwrap();
        assert_eq!(again, path);
        assert_eq!(server.hits("/img/poster.jpg"), 1);
        assert_eq!(cache.cached_path(&url), Some(path));

        // PNG with a charset parameter is accepted.
        let png = cache.fetch(&server.url("/img/backdrop.png")).await.unwrap();
        assert_eq!(png.extension().unwrap(), "png");

        // GIF is not on the allowlist.
        let err = cache.fetch(&server.url("/img/anim.gif")).await.unwrap_err();
        assert!(matches!(err, ImageCacheError::UnsupportedContentType(_)));

        // Declared jpeg but garbage bytes: rejected by magic check.
        let err = cache.fetch(&server.url("/img/fake.jpg")).await.unwrap_err();
        assert!(matches!(err, ImageCacheError::InvalidImage("jpg")));

        // 404 surfaces as a typed status error.
        let err = cache.fetch(&server.url("/img/nope.jpg")).await.unwrap_err();
        assert!(matches!(err, ImageCacheError::HttpStatus(404)));

        // Scheme rules: plaintext remote and non-http schemes rejected
        // before any request is made.
        for bad in [
            "http://example.org/p.jpg",
            "ftp://example.org/p.jpg",
            "https://user:pass@example.org/p.jpg",
            "not a url",
        ] {
            let err = cache.fetch(bad).await.unwrap_err();
            assert!(
                matches!(err, ImageCacheError::InvalidUrl(_)),
                "{bad} should be InvalidUrl, got {err:?}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// T15-1: 32 concurrent cold fetches of one URL coalesce into a
    /// single download (was 32 server hits before singleflight).
    /// The 200 ms fixture delay keeps the leader in flight while
    /// the other 31 callers arrive, so they truly wait on the gate
    /// rather than merely hitting the warmed cache afterwards.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_cold_fetches_coalesce_to_one_download() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/img/stampede.jpg",
            FixtureResponse::bytes("image/jpeg", complete_jpeg(2048))
                .with_delay(Duration::from_millis(200)),
        );
        let dir = temp_dir("singleflight");
        let cache = Arc::new(
            ImageCache::with_config(
                &dir,
                ImageCacheConfig {
                    allow_local_http: true,
                    ..ImageCacheConfig::default()
                },
            )
            .unwrap(),
        );
        let url = server.url("/img/stampede.jpg");
        let mut tasks = Vec::new();
        for _ in 0..32 {
            let cache = Arc::clone(&cache);
            let url = url.clone();
            tasks.push(tokio::spawn(async move { cache.fetch(&url).await }));
        }
        let mut paths = Vec::new();
        for task in tasks {
            paths.push(task.await.unwrap().unwrap());
        }
        assert_eq!(server.hits("/img/stampede.jpg"), 1);
        assert!(paths.iter().all(|path| path == &paths[0]));
        assert!(paths[0].exists());
        // The gate map is bounded by in-flight URLs: empty afterwards.
        assert!(cache.inflight.lock().unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// T15-1 failure path: when the leader's download fails, waiters
    /// fetch directly instead of serially retrying behind each
    /// other — every caller still gets its own typed error and no
    /// caller hangs or is served a phantom success.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_cold_fetches_all_fail_when_leader_fails() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/img/broken.jpg",
            FixtureResponse::status(500).with_delay(Duration::from_millis(100)),
        );
        let dir = temp_dir("singleflight-fail");
        let cache = Arc::new(
            ImageCache::with_config(
                &dir,
                ImageCacheConfig {
                    allow_local_http: true,
                    ..ImageCacheConfig::default()
                },
            )
            .unwrap(),
        );
        let url = server.url("/img/broken.jpg");
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let cache = Arc::clone(&cache);
            let url = url.clone();
            tasks.push(tokio::spawn(async move { cache.fetch(&url).await }));
        }
        for task in tasks {
            let err = task.await.unwrap().unwrap_err();
            assert!(matches!(err, ImageCacheError::HttpStatus(500)), "{err:?}");
        }
        // No negative caching and no coalesced failure: each caller
        // made exactly one attempt, as before singleflight.
        assert_eq!(server.hits("/img/broken.jpg"), 8);
        assert!(cache.inflight.lock().unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn per_image_cap_enforced() {
        let server = FixtureServer::start().await;
        let dir = temp_dir("cap");
        let config = ImageCacheConfig {
            max_total_bytes: 1024 * 1024,
            max_image_bytes: 4096,
            ttl: Duration::from_secs(3600),
            allow_local_http: true,
        };
        let cache = ImageCache::with_config(&dir, config).unwrap();
        let err = cache.fetch(&server.url("/img/big.jpg")).await.unwrap_err();
        assert!(matches!(err, ImageCacheError::TooLarge { limit: 4096 }));
        assert_eq!(cache.stats().unwrap().files, 0, "nothing cached");

        // Invalid configurations are rejected up front.
        let bad = ImageCacheConfig {
            max_total_bytes: 100,
            max_image_bytes: 200,
            ttl: Duration::from_secs(1),
            allow_local_http: false,
        };
        assert!(matches!(
            ImageCache::with_config(&dir, bad),
            Err(ImageCacheError::InvalidConfig(_))
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn ttl_expiry_and_lru_eviction() {
        let server = FixtureServer::start().await;
        // Distinct image URLs so each lands in its own cache file.
        for i in 0..4 {
            server.set_route(
                &format!("/img/p{i}.jpg"),
                FixtureResponse::bytes("image/jpeg", complete_jpeg(1000)),
            );
        }
        let dir = temp_dir("lru");
        let config = ImageCacheConfig {
            max_total_bytes: 2500, // room for two 1000-byte images
            max_image_bytes: 2000,
            ttl: Duration::from_secs(3600),
            allow_local_http: true,
        };
        let cache = ImageCache::with_config(&dir, config).unwrap();
        let now = SystemTime::now();
        let p0 = cache.fetch(&server.url("/img/p0.jpg")).await.unwrap();
        set_mtime(&p0, now - Duration::from_secs(300));
        let p1 = cache.fetch(&server.url("/img/p1.jpg")).await.unwrap();
        set_mtime(&p1, now - Duration::from_secs(200));
        // Touching p0 via a cache hit makes p1 the LRU entry.
        assert_eq!(
            cache.cached_path(&server.url("/img/p0.jpg")),
            Some(p0.clone())
        );
        set_mtime(&p0, now - Duration::from_secs(100));
        // Third image pushes total to 3000 > 2500: p1 (oldest) evicted.
        let p2 = cache.fetch(&server.url("/img/p2.jpg")).await.unwrap();
        assert!(p0.exists() && p2.exists());
        assert!(!p1.exists(), "least-recently-used evicted");
        assert!(cache.stats().unwrap().total_bytes <= 2500);

        // TTL: age p0 past the TTL; cached_path reports a miss and
        // removes it, prune reports the other expired entry.
        set_mtime(&p0, now - Duration::from_secs(7200));
        assert_eq!(cache.cached_path(&server.url("/img/p0.jpg")), None);
        assert!(!p0.exists());
        set_mtime(&p2, now - Duration::from_secs(7200));
        let report = cache.prune().unwrap();
        assert_eq!(report.removed_expired, 1);
        assert_eq!(report.stats.files, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn poster_private_literal_refused() {
        let server = FixtureServer::start().await;
        let dir = temp_dir("private");
        // Default construction: public-egress policy, no local allowance.
        let cache = ImageCache::new(&dir).unwrap();
        assert!(!cache.config().allow_local_http);

        // Addon-supplied poster pointing at loopback (the V1 proof),
        // plus the rest of the non-global table: all refused before
        // any request is dialed.
        let port = server.base.rsplit(':').next().unwrap();
        for bad in [
            format!("http://127.0.0.1:{port}/img/poster.jpg"),
            "https://127.0.0.1/img/poster.jpg".to_owned(),
            "https://192.168.1.1/poster.jpg".to_owned(),
            "https://10.0.0.5/poster.jpg".to_owned(),
            "https://169.254.169.254/latest/meta-data".to_owned(),
            "https://100.64.0.1/poster.jpg".to_owned(),
            "https://[::1]/poster.jpg".to_owned(),
            "https://[::ffff:127.0.0.1]/poster.jpg".to_owned(),
            "https://[fd00::1]/poster.jpg".to_owned(),
            "https://nas.local/poster.jpg".to_owned(),
            "https://printer/poster.jpg".to_owned(),
            "https://example.org:8443/poster.jpg".to_owned(),
            "https://user:pass@example.org/poster.jpg".to_owned(),
        ] {
            let err = cache.fetch(&bad).await.unwrap_err();
            assert!(
                matches!(err, ImageCacheError::InvalidUrl(_)),
                "{bad} should be refused, got {err:?}"
            );
        }
        assert_eq!(server.hits("/img/poster.jpg"), 0, "victim never dialed");
        assert_eq!(cache.stats().unwrap().files, 0, "nothing cached");

        // The explicit local allowance opens loopback http only; LAN
        // literals stay refused even then.
        server.set_route(
            "/img/poster.jpg",
            FixtureResponse::bytes("image/jpeg", complete_jpeg(2048)),
        );
        let local = ImageCache::with_config(
            &dir,
            ImageCacheConfig {
                allow_local_http: true,
                ..ImageCacheConfig::default()
            },
        )
        .unwrap();
        assert!(local.fetch(&server.url("/img/poster.jpg")).await.is_ok());
        assert!(matches!(
            local.fetch("https://192.168.1.1/poster.jpg").await,
            Err(ImageCacheError::InvalidUrl(_))
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn decode_size_hint_and_dimension_probe() {
        // Hint accounting matches the entry-byte contract.
        assert_eq!(
            DecodeSizeHint::POSTER_COMPACT.resident_bytes(),
            ImageCache::POSTER_COMPACT_ENTRY_BYTES
        );
        assert_eq!(
            DecodeSizeHint::HERO.resident_bytes(),
            ImageCache::HERO_ENTRY_BYTES
        );
        assert_eq!(
            DecodeSizeHint::POSTER_COMPACT.batch_cap(
                ImageCache::POSTER_DECODED_BUDGET_BYTES,
                0,
                usize::MAX
            ),
            ImageCache::POSTER_COMPACT_DECODE_BATCH_CAP
        );
        // Downscale to fit, aspect preserved, never upscale.
        assert_eq!(
            DecodeSizeHint::POSTER_COMPACT.target_size(1000, 1500),
            (296, 444)
        );
        assert_eq!(
            DecodeSizeHint::POSTER_COMPACT.target_size(200, 300),
            (200, 300)
        );
        assert_eq!(DecodeSizeHint::HERO.target_size(3840, 2160), (1920, 1080));
        assert_eq!(DecodeSizeHint::HERO.target_size(0, 2160), (0, 0));

        // PNG IHDR.
        let mut png = complete_png(64);
        png[16..20].copy_from_slice(&500u32.to_be_bytes());
        png[20..24].copy_from_slice(&750u32.to_be_bytes());
        assert_eq!(image_dimensions("png", &png), Some((500, 750)));
        // JPEG SOF0 after an APP0 segment.
        let jpeg = [
            0xFF, 0xD8, // SOI
            0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, // APP0 len 4
            0xFF, 0xC0, 0x00, 0x0B, 0x08, // SOF0 len 11, precision 8
            0x02, 0xEE, // height 750
            0x01, 0xF4, // width 500
            0x01, 0x01, 0x11, 0x00, 0xFF, 0xD9,
        ];
        assert_eq!(image_dimensions("jpg", &jpeg), Some((500, 750)));
        // WebP VP8X: 24-bit LE (w-1)/(h-1).
        let mut webp = b"RIFF\x16\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00".to_vec();
        webp.extend_from_slice(&[0; 4]);
        webp.extend_from_slice(&[0x7F, 0x07, 0x00]); // 1920-1
        webp.extend_from_slice(&[0x37, 0x04, 0x00]); // 1080-1
        assert_eq!(image_dimensions("webp", &webp), Some((1920, 1080)));
        // Unparseable headers declare nothing.
        assert_eq!(image_dimensions("jpg", &complete_jpeg(64)), None);
        assert_eq!(image_dimensions("gif", &png), None);
    }

    /// W7: distinct-URL downloads are concurrency-bounded, a
    /// declared-dimension bomb is refused before caching, and
    /// downloads within the tracked bound skip the prune scan
    /// (expired untouched entries linger until explicit prune,
    /// while access still refuses them).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn download_cap_dimension_bomb_and_tracked_prune() {
        let server = FixtureServer::start().await;
        for i in 0..32 {
            server.set_route(
                &format!("/img/d{i}.jpg"),
                FixtureResponse::bytes("image/jpeg", complete_jpeg(2048))
                    .with_delay(Duration::from_millis(100)),
            );
        }
        // PNG declaring 20000x20000 (400 MP) in IHDR.
        let mut bomb = complete_png(128);
        bomb[16..20].copy_from_slice(&20_000u32.to_be_bytes());
        bomb[20..24].copy_from_slice(&20_000u32.to_be_bytes());
        server.set_route("/img/bomb.png", FixtureResponse::bytes("image/png", bomb));

        let dir = temp_dir("w7");
        let cache = Arc::new(
            ImageCache::with_config(
                &dir,
                ImageCacheConfig {
                    allow_local_http: true,
                    ..ImageCacheConfig::default()
                },
            )
            .unwrap(),
        );
        let start = std::time::Instant::now();
        let mut tasks = Vec::new();
        for i in 0..32 {
            let (cache, url) = (Arc::clone(&cache), server.url(&format!("/img/d{i}.jpg")));
            tasks.push(tokio::spawn(
                async move { cache.fetch(&url).await.unwrap() },
            ));
        }
        for task in tasks {
            task.await.unwrap();
        }
        // 32 x 100 ms at cap 8 => >=4 waves (~400 ms); unbounded
        // would finish in ~1 wave. Generous lower bound for CI.
        assert!(
            start.elapsed() >= Duration::from_millis(300),
            "downloads not bounded: {:?}",
            start.elapsed()
        );
        assert_eq!(cache.stats().unwrap().files, 32);

        let err = cache.fetch(&server.url("/img/bomb.png")).await.unwrap_err();
        assert!(
            matches!(err, ImageCacheError::InvalidImage("png")),
            "{err:?}"
        );
        assert_eq!(cache.stats().unwrap().files, 32, "bomb not cached");

        // Touch throttle: a fresh hit does not rewrite mtime.
        let path = cache.cached_path(&server.url("/img/d0.jpg")).unwrap();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert!(cache.cached_path(&server.url("/img/d0.jpg")).is_some());
        let after = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(before, after);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
