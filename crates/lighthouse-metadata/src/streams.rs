//! Stream + subtitle resolution (M5/M6 prep): fan-out to every
//! installed addon that can answer `stream`/`subtitles` for a
//! `(kind, external_id)` — episode IDs included — with every result
//! gated before it can reach the UI or player.
//!
//! Design notes (SPI-02/04/13/14/26/29 in
//! `docs/STREMIO_ISSUE_INTELLIGENCE.md`, `docs/PLAYER_SPIKE.md` §1):
//! - Legible emptiness: the result carries one [`AddonQueryOutcome`]
//!   per *installed* addon — queried or not, and why not (disabled,
//!   no such resource, kind/idPrefix mismatch) — with a
//!   timeout/http/invalid/network/empty taxonomy, so an empty screen
//!   can name exactly what happened instead of spinning.
//! - Bounded fan-out: the service semaphore (default 8) plus a
//!   per-addon deadline (default 5 s) that covers semaphore queueing
//!   as well as the fetch. (Reassessed against adversarial evidence:
//!   starting the clock after permit acquisition made total
//!   `streams()` latency grow unboundedly with addon count and
//!   queued addons never reported `Timeout`; the soft-deadline API
//!   only protected opt-in callers. The deadline is a screen-level
//!   budget, so queueing counts against it.) A slow/broken/starved
//!   addon degrades to its outcome row, never a failed screen. Each addon is fetched with its own egress trust class
//!   derived from its base, exactly like catalog/meta.
//! - Health: each queried addon records one outcome per fan-out
//!   (closed error kinds only) and degraded addons are
//!   deprioritized/skipped between recovery probes, reported as
//!   `NotQueriedReason::Degraded`; fresh cache still serves. See
//!   `crate::health`.
//! - Gate before return: every stream passes
//!   `lighthouse_addon::classify_stream_for` (confirmed-local base passed
//!   only for confirmed-local addons, so same-origin local servers
//!   work and cross-origin LAN targets still refuse). Only
//!   `Playable` streams are returned; `External` and `Unsupported`
//!   are counted with coarse reasons and their URLs are dropped —
//!   never in outcomes, errors, `Debug`, or logs. Subtitles (fan-out
//!   and stream-embedded) pass `classify_subtitle_for` the same way.
//! - Conservative badges/ranking: resolution/HDR/codec/audio hints
//!   are parsed from name/title with exact-token matching only
//!   (`HDRip` is not HDR, a bare `1080` is not 1080p) and are
//!   presentation hints, never a pre-filter (SPI-04). Ranking is
//!   deterministic: camera-copy sources last, then resolution, then
//!   source-quality hint, then extension list order
//!   (install time, then name), then response order.
//!   Seekability is [`Seekability::Unknown`] until the engine probes
//!   the source (SPI-26) — it is labelled, never claimed.
//! - Identity (SPI-14): the requested ID is preserved verbatim as
//!   `requested_id`/`library_key` in the result. Nothing an addon
//!   returns re-keys it.
//! - Cache: short TTL in `cached_metadata`, keyed by SHA-256 of the
//!   request (no plaintext media ID, filename, or video hash in the
//!   key). Keys deliberately sit under the `meta:v1|<len>:<addon>|…`
//!   prefix the DB's uninstall purge already matches, so uninstalling
//!   an addon purges its cached stream/subtitle payloads today;
//!   rename to `stream:v1` when the DB purge learns that prefix
//!   (short TTL makes the rename safe). Raw payloads are cached like
//!   catalog/meta, so the purge matters: they can contain signed
//!   stream URLs and `proxyHeaders`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::time::Duration;

use lighthouse_addon::{
    classify_stream_for, classify_subtitle_for, redact_origin, stream_url,
    subtitles_url_with_extra, AddonClient, AddonError, HttpErrorKind, ProxyHeaders, Stream,
    StreamClass, Subtitle, TrustClass, UnsupportedReason,
};
use lighthouse_core::{MediaId, MediaKind};
use lighthouse_db::ExtensionErrorKind;
use serde::Deserialize;
use tokio::task::JoinSet;
use url::Url;

use crate::health::{error_kind, GateDecision, HealthGate, HealthOutcome, OutcomeCollector};
use crate::image_cache::sha256_hex;
use crate::service::{
    base_fingerprint, effective_ttl, expiry, fetch_addon_json_retrying, now_secs, redact_text,
    validate_addon_base, MetadataService, ServiceError,
};

/// Per-addon processing caps. The transport already bounds bodies at
/// 4 MiB; these bound the work a pathological (or merely huge)
/// response can make us do. Excess entries are counted malformed.
const MAX_STREAMS_PER_ADDON: usize = 500;
const MAX_SUBTITLES_PER_ADDON: usize = 500;

/// Cap for untrusted display labels (stream name/title/description,
/// subtitle label), in chars. Matches the catalog title cap
/// (`MAX_TITLE_CHARS` in `addon.rs`); without it a label could be
/// as large as the whole 4 MiB transport body, and `parse_hints`
/// would uppercase-copy all of it per stream.
const MAX_STREAM_LABEL_CHARS: usize = 512;

// ---- Requests -----------------------------------------------------------

/// What to resolve streams for. `external_id` is the raw addon ID —
/// for an episode, the episode ID (e.g. `tt0000010:1:2`) with
/// `kind == MediaKind::Episode` (queried as `series`, like meta).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamRequest {
    pub kind: MediaKind,
    pub external_id: String,
    /// The library identity this resolution belongs to, echoed back
    /// untouched (SPI-14) so progress/library writes key off the
    /// requested ID, never an addon-returned alias.
    pub library_key: Option<MediaId>,
}

impl StreamRequest {
    pub fn new(kind: MediaKind, external_id: impl Into<String>) -> Self {
        Self {
            kind,
            external_id: external_id.into(),
            library_key: None,
        }
    }
    pub fn with_library_key(mut self, library_key: MediaId) -> Self {
        self.library_key = Some(library_key);
        self
    }
}

/// What to resolve subtitles for. The optional extras are sent when
/// present (SPI-13: omitting `filename` breaks relevance sorting in
/// real subtitle addons); they are hashed into the cache key, never
/// stored plaintext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleRequest {
    pub kind: MediaKind,
    pub external_id: String,
    pub library_key: Option<MediaId>,
    /// Filename of the chosen stream, when known.
    pub filename: Option<String>,
    /// OpenSubtitles-style hash of the chosen stream, when known.
    pub video_hash: Option<String>,
    /// Size in bytes of the chosen stream, when known.
    pub video_size: Option<u64>,
    /// The same movie or episode under its IMDb ID, when `external_id` uses
    /// another catalog's numbering. Most subtitle providers know only this.
    pub shared_id: Option<String>,
}

impl SubtitleRequest {
    pub fn new(kind: MediaKind, external_id: impl Into<String>) -> Self {
        Self {
            kind,
            external_id: external_id.into(),
            library_key: None,
            filename: None,
            video_hash: None,
            video_size: None,
            shared_id: None,
        }
    }
    pub fn with_library_key(mut self, library_key: MediaId) -> Self {
        self.library_key = Some(library_key);
        self
    }
    /// The torrent's release name says which subtitles are in sync with it.
    pub fn for_torrent(mut self, source: &TorrentSource) -> Self {
        self.filename = source.file_name.clone();
        self
    }
    /// Carry the chosen stream's identity into the subtitle query.
    pub fn for_stream(mut self, stream: &ResolvedStream) -> Self {
        self.filename = stream.filename.clone();
        self.video_hash = stream.video_hash.clone();
        self.video_size = stream.video_size;
        self
    }
}

// ---- Per-addon outcomes --------------------------------------------------

/// Which resource an outcome describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceKind {
    Stream,
    Subtitles,
}

impl ResourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stream => "stream",
            Self::Subtitles => "subtitles",
        }
    }
}

/// Why an addon was not queried at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotQueriedReason {
    /// Installed but disabled (including hint-disabled installs).
    Disabled,
    /// The manifest declares no such resource (e.g. metadata-only).
    NoResource,
    /// Resource declared, but not for this kind / ID prefix.
    KindOrIdNotSupported,
    /// No stored manifest; reinstalling fixes it.
    NoManifest,
    /// No stored transport URL; reinstalling fixes it.
    NoTransportUrl,
    /// Stored transport URL no longer validates.
    InvalidTransportUrl,
    /// Degraded after repeated recorded failures and still in
    /// the recovery-probe cooldown (`crate::health`); it will be
    /// retried automatically. Fresh cache, when present, is
    /// served instead of this outcome.
    Degraded,
}

impl NotQueriedReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::NoResource => "does not provide this resource",
            Self::KindOrIdNotSupported => "does not serve this kind or ID",
            Self::NoManifest => "no stored manifest; reinstall it",
            Self::NoTransportUrl => "no transport URL; reinstall it",
            Self::InvalidTransportUrl => "invalid transport URL; reinstall it",
            Self::Degraded => {
                "temporarily skipped after repeated failures; will retry automatically"
            }
        }
    }
}

/// Per-addon result taxonomy for empty states (SPI-02). `Ok` means a
/// valid non-empty response (some entries may still be unsupported);
/// `Empty` means a valid response with zero entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddonOutcomeStatus {
    Ok,
    Empty,
    Timeout,
    Http(u16),
    /// Unparseable / wrong-shaped / oversized response, or a response
    /// refused by the egress policy.
    Invalid,
    /// Transport failure that is not a timeout (DNS, TLS, connect…).
    Network,
    /// Still in flight when a soft deadline cut the fan-out short
    /// (partial result, AGG-05). Not a failure: re-querying (the
    /// late payload is not cached) or waiting resolves it.
    Pending,
    Unsupported(NotQueriedReason),
}

impl AddonOutcomeStatus {
    pub fn label(self) -> String {
        match self {
            Self::Ok => "ok".into(),
            Self::Empty => "no results".into(),
            Self::Timeout => "timed out".into(),
            Self::Http(status) => format!("HTTP {status}"),
            Self::Invalid => "invalid response".into(),
            Self::Network => "network error".into(),
            Self::Pending => "still loading".into(),
            Self::Unsupported(reason) => reason.label().into(),
        }
    }
    pub fn is_failure(self) -> bool {
        matches!(
            self,
            Self::Timeout | Self::Http(_) | Self::Invalid | Self::Network
        )
    }
}

/// Coarse, URL-free reason a returned stream/subtitle was not
/// accepted. Safe to log and show; carries no addon-supplied string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnsupportedStreamReason {
    Torrent,
    YouTube,
    MissingSource,
    InvalidUrl,
    UnsupportedScheme,
    /// Refused by the egress policy (plaintext remote, LAN/loopback/
    /// metadata target, embedded credentials, non-443 public port…).
    EgressRefused,
    /// A browser link (`externalUrl`), not playable in-app. Counted,
    /// not returned: opening externals is a separate UI decision.
    ExternalLink,
    /// Entry did not parse as a stream/subtitle object at all.
    MalformedEntry,
    /// Entry arrived beyond the per-addon processing cap. A
    /// merely-large response, not a broken one — reported
    /// distinctly so empty states don't mislabel the addon.
    OverCap,
}

impl UnsupportedStreamReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::Torrent => "peer-to-peer (not supported)",
            Self::YouTube => "YouTube (not supported)",
            Self::MissingSource => "no source",
            Self::InvalidUrl => "invalid URL",
            Self::UnsupportedScheme => "unsupported scheme",
            Self::EgressRefused => "blocked by network policy",
            Self::ExternalLink => "external link",
            Self::MalformedEntry => "malformed entry",
            Self::OverCap => "over per-addon cap",
        }
    }
}

impl From<&UnsupportedReason> for UnsupportedStreamReason {
    fn from(reason: &UnsupportedReason) -> Self {
        match reason {
            UnsupportedReason::Torrent => Self::Torrent,
            UnsupportedReason::YouTube => Self::YouTube,
            UnsupportedReason::MissingSource => Self::MissingSource,
            UnsupportedReason::InvalidUrl(_) => Self::InvalidUrl,
            UnsupportedReason::UnsupportedScheme(_) => Self::UnsupportedScheme,
            UnsupportedReason::Egress(_) => Self::EgressRefused,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsupportedCount {
    pub reason: UnsupportedStreamReason,
    pub count: usize,
}

/// One installed addon's outcome, in extension list order. This is the
/// layer attribution the empty state renders: which addon, which
/// resource, queried or not, cache or network, how many came back,
/// how many survived the gate, and why the rest did not.
#[derive(Clone, PartialEq, Eq)]
pub struct AddonQueryOutcome {
    pub addon_id: String,
    pub addon_name: String,
    pub resource: ResourceKind,
    pub queried: bool,
    pub from_cache: bool,
    pub status: AddonOutcomeStatus,
    /// Entries in the addon's response (0 when not queried/failed).
    pub returned: usize,
    /// Entries that passed the gate (before cross-addon dedup).
    pub accepted: usize,
    /// Gate rejections by reason, first-seen order.
    pub unsupported: Vec<UnsupportedCount>,
    /// Redacted plain-language detail for failures; never a URL.
    pub message: Option<String>,
}

impl fmt::Debug for AddonQueryOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // S4: addon id/name/message are addon-controlled strings.
        f.debug_struct("AddonQueryOutcome")
            .field("addon_id", &redact_text(&self.addon_id))
            .field("addon_name", &redact_text(&self.addon_name))
            .field("resource", &self.resource)
            .field("queried", &self.queried)
            .field("from_cache", &self.from_cache)
            .field("status", &self.status)
            .field("returned", &self.returned)
            .field("accepted", &self.accepted)
            .field("unsupported", &self.unsupported)
            .field("message", &self.message.as_deref().map(redact_text))
            .finish()
    }
}

impl AddonQueryOutcome {
    fn not_queried(
        addon_id: String,
        addon_name: String,
        resource: ResourceKind,
        reason: NotQueriedReason,
    ) -> Self {
        Self {
            addon_id,
            addon_name,
            resource,
            queried: false,
            from_cache: false,
            status: AddonOutcomeStatus::Unsupported(reason),
            returned: 0,
            accepted: 0,
            unsupported: Vec::new(),
            message: None,
        }
    }
    pub fn unsupported_total(&self) -> usize {
        self.unsupported.iter().map(|u| u.count).sum()
    }
}

fn count_unsupported(counts: &mut Vec<UnsupportedCount>, reason: UnsupportedStreamReason) {
    if let Some(entry) = counts.iter_mut().find(|u| u.reason == reason) {
        entry.count += 1;
    } else {
        counts.push(UnsupportedCount { reason, count: 1 });
    }
}

// ---- Resolved streams ----------------------------------------------------

/// Whether the source supports seeking. Unknown until the playback
/// engine probes it (Range behaviour is a property of the host, not
/// the label — SPI-26); resolution never claims otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seekability {
    Unknown,
}

impl Seekability {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "Seek unknown",
        }
    }
}

/// A plain-language presentation badge parsed conservatively from the
/// stream's name/title (plus filename/URL extension for container).
/// Hints only: absence proves nothing, presence is the addon's claim.
#[derive(Clone, PartialEq, Eq)]
pub enum StreamBadge {
    /// e.g. `1080p`, `4K`.
    Resolution(String),
    Hdr,
    Hdr10Plus,
    DolbyVision,
    /// e.g. `AV1`, `HEVC`, `H.264`.
    VideoCodec(&'static str),
    /// e.g. `Atmos`, `DTS-HD`, `AAC`.
    Audio(&'static str),
    /// e.g. `MKV`, `MP4`, `HLS`.
    Container(&'static str),
    /// e.g. `1.4 GB` (from `videoSize` or a size in the title).
    Size(String),
    Seekability(Seekability),
}

impl fmt::Debug for StreamBadge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Resolution(label) => f
                .debug_tuple("Resolution")
                .field(&redact_text(label))
                .finish(),
            Self::Hdr => f.write_str("Hdr"),
            Self::Hdr10Plus => f.write_str("Hdr10Plus"),
            Self::DolbyVision => f.write_str("DolbyVision"),
            Self::VideoCodec(codec) => f.debug_tuple("VideoCodec").field(codec).finish(),
            Self::Audio(codec) => f.debug_tuple("Audio").field(codec).finish(),
            Self::Container(codec) => f.debug_tuple("Container").field(codec).finish(),
            Self::Size(label) => f.debug_tuple("Size").field(&redact_text(label)).finish(),
            Self::Seekability(seekability) => {
                f.debug_tuple("Seekability").field(seekability).finish()
            }
        }
    }
}

impl StreamBadge {
    pub fn label(&self) -> String {
        match self {
            Self::Resolution(label) | Self::Size(label) => label.clone(),
            Self::Hdr => "HDR".into(),
            Self::Hdr10Plus => "HDR10+".into(),
            Self::DolbyVision => "Dolby Vision".into(),
            Self::VideoCodec(codec) | Self::Audio(codec) | Self::Container(codec) => {
                (*codec).into()
            }
            Self::Seekability(seekability) => seekability.label().into(),
        }
    }
}

/// One gate-passed playable stream, ranked. `url` is the gated URL;
/// reconstruct the addon stream with [`Self::to_addon_stream`] for
/// the player gate, which re-classifies before anything plays.
#[derive(Clone, PartialEq)]
pub struct ResolvedStream {
    pub addon_id: String,
    pub addon_name: String,
    /// Other addons that returned the identical gated URL (deduped).
    pub also_from: Vec<String>,
    pub name: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub url: Url,
    /// Parsed resolution height hint (2160 for 4K), if labelled.
    pub resolution: Option<u16>,
    pub badges: Vec<StreamBadge>,
    pub seekability: Seekability,
    pub binge_group: Option<String>,
    pub filename: Option<String>,
    pub video_hash: Option<String>,
    pub video_size: Option<u64>,
    pub not_web_ready: bool,
    /// Untrusted addon headers; the player gate allowlists them.
    /// Never log values.
    pub proxy_headers: Option<ProxyHeaders>,
    /// Gate-passed subtitles embedded in the stream entry.
    pub embedded_subtitles: Vec<ResolvedSubtitle>,
    /// Embedded subtitles the gate refused (URLs dropped).
    pub rejected_embedded_subtitles: usize,
}

impl ResolvedStream {
    pub fn host(&self) -> Option<&str> {
        self.url.host_str()
    }
    /// Display label: name, else title's first line, else addon name.
    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .filter(|n| !n.trim().is_empty())
            .or_else(|| {
                self.title
                    .as_deref()
                    .and_then(|t| t.lines().next())
                    .filter(|t| !t.trim().is_empty())
            })
            .unwrap_or(&self.addon_name)
    }
    /// The addon stream this was resolved from, for
    /// `lighthouse_player::gate::GatedStream::from_stream`. The caller
    /// must still pass the confirmed-local base for local addons;
    /// see [`StreamResolution::confirmed_local_base_for`].
    pub fn to_addon_stream(&self) -> Stream {
        Stream {
            url: Some(self.url.to_string()),
            name: self.name.clone(),
            title: self.title.clone(),
            description: self.description.clone(),
            subtitles: self
                .embedded_subtitles
                .iter()
                .map(ResolvedSubtitle::to_addon_subtitle)
                .collect(),
            behavior_hints: lighthouse_addon::StreamBehaviorHints {
                binge_group: self.binge_group.clone(),
                not_web_ready: self.not_web_ready,
                proxy_headers: self.proxy_headers.clone(),
                filename: self.filename.clone(),
                video_hash: self.video_hash.clone(),
                video_size: self.video_size,
                country_whitelist: Vec::new(),
            },
            ..Stream::default()
        }
    }
}

impl fmt::Debug for ResolvedStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // S4: redacted origin only (stream URLs are often signed and
        // a token may live in a subdomain label); the addon-controlled
        // `name`/`title`/`filename`/headers are dropped entirely.
        f.debug_struct("ResolvedStream")
            .field("addon_id", &redact_text(&self.addon_id))
            .field("url", &redact_origin(&self.url))
            .field("resolution", &self.resolution)
            .field("badges", &self.badges)
            .field("seekability", &self.seekability)
            .field("embedded_subtitles", &self.embedded_subtitles.len())
            .field(
                "rejected_embedded_subtitles",
                &self.rejected_embedded_subtitles,
            )
            .finish_non_exhaustive()
    }
}

/// A validated BitTorrent reference. The application owns transport startup.
#[derive(Clone, PartialEq, Eq)]
pub struct TorrentSource {
    pub info_hash: String,
    pub file_index: Option<usize>,
    pub resolution: Option<u16>,
    pub addon_id: String,
    pub seed_hint: Option<u32>,
    pub camera_copy: bool,
    pub trackers: Vec<String>,
    /// Release or file name, for matching subtitles.
    pub file_name: Option<String>,
}

impl TorrentSource {
    pub fn from_stream(stream: &Stream, addon_id: &str) -> Option<Self> {
        let info_hash = stream.info_hash.as_deref()?;
        if info_hash.len() != 40 || !info_hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let file_index = match stream.file_idx {
            Some(index) => Some(
                usize::try_from(index)
                    .ok()
                    .filter(|index| *index <= 10_000)?,
            ),
            None => None,
        };
        let hints = parse_hints(stream.name.as_deref(), stream.title.as_deref());
        let seed_hint = [&stream.title, &stream.description]
            .into_iter()
            .flatten()
            .find_map(|label| {
                let (_, tail) = label.split_once('👤')?;
                let tail = tail.trim_start();
                let end = tail
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(tail.len());
                tail[..end].parse().ok()
            });
        let trackers = stream
            .sources
            .iter()
            .take(32)
            .filter_map(|hint| {
                let tracker = hint.strip_prefix("tracker:")?;
                if tracker.len() > 512 {
                    return None;
                }
                let url = Url::parse(tracker).ok()?;
                (matches!(url.scheme(), "https" | "udp")
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none())
                .then(|| url.to_string())
            })
            .take(6)
            .collect();
        Some(Self {
            info_hash: info_hash.to_ascii_lowercase(),
            file_index,
            resolution: hints.resolution,
            addon_id: addon_id.to_owned(),
            seed_hint,
            camera_copy: hints.camera_copy,
            trackers,
            file_name: stream
                .behavior_hints
                .filename
                .as_deref()
                .or_else(|| {
                    let label = stream.title.as_deref().or(stream.description.as_deref())?;
                    label.lines().map(str::trim).find(|line| line.len() > 8)
                })
                .filter(|name| name.len() <= 240)
                .map(str::to_owned),
        })
    }
}

/// Result of [`MetadataService::streams`]. `streams` is ranked,
/// playable-only, deduped by gated URL; `outcomes` explains every
/// installed addon, including when `streams` is empty.
#[derive(Clone, PartialEq)]
pub struct StreamResolution {
    pub requested_kind: MediaKind,
    /// The requested ID, verbatim (episode ID for episodes).
    pub requested_id: String,
    /// Echoed from the request; the library/progress key (SPI-14).
    pub library_key: Option<MediaId>,
    pub streams: Vec<ResolvedStream>,
    pub torrents: Vec<TorrentSource>,
    pub outcomes: Vec<AddonQueryOutcome>,
    /// Identical gated URLs removed across addons.
    pub duplicates_removed: usize,
    /// Confirmed-local bases by addon ID, for the player gate: a
    /// same-origin local stream only re-classifies as playable when
    /// the gate is given its addon's base. Public addons are absent.
    confirmed_local_bases: HashMap<String, Url>,
}

impl fmt::Debug for StreamResolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // S4: `confirmed_local_bases` holds full local base URLs,
        // config token in the path included — derived Debug printed
        // them verbatim. Show redacted origins keyed by redacted
        // addon id; streams/outcomes redact via their own Debug.
        let bases: std::collections::BTreeMap<String, String> = self
            .confirmed_local_bases
            .iter()
            .map(|(id, base)| (redact_text(id), redact_origin(base)))
            .collect();
        f.debug_struct("StreamResolution")
            .field("requested_kind", &self.requested_kind)
            .field("requested_id", &redact_text(&self.requested_id))
            .field(
                "library_key",
                &self
                    .library_key
                    .as_ref()
                    .map(|key| redact_text(&key.to_string())),
            )
            .field("streams", &self.streams)
            .field("torrent_count", &self.torrents.len())
            .field("outcomes", &self.outcomes)
            .field("duplicates_removed", &self.duplicates_removed)
            .field("confirmed_local_bases", &bases)
            .finish()
    }
}

impl StreamResolution {
    pub fn is_empty(&self) -> bool {
        self.streams.is_empty()
    }
    /// Any installed addon declares a stream resource at all
    /// (distinguishes "metadata-only install" in the empty state).
    pub fn has_stream_addon(&self) -> bool {
        self.outcomes.iter().any(|o| {
            !matches!(
                o.status,
                AddonOutcomeStatus::Unsupported(NotQueriedReason::NoResource)
            )
        })
    }
    pub fn queried(&self) -> impl Iterator<Item = &AddonQueryOutcome> {
        self.outcomes.iter().filter(|o| o.queried)
    }
    /// Addons still in flight when a soft deadline produced this
    /// partial result (empty for a complete resolution).
    pub fn pending(&self) -> impl Iterator<Item = &AddonQueryOutcome> {
        self.outcomes
            .iter()
            .filter(|o| o.status == AddonOutcomeStatus::Pending)
    }
    pub fn is_partial(&self) -> bool {
        self.pending().next().is_some()
    }
    pub fn failures(&self) -> impl Iterator<Item = &AddonQueryOutcome> {
        self.outcomes.iter().filter(|o| o.status.is_failure())
    }
    pub fn unsupported_total(&self) -> usize {
        self.outcomes.iter().map(|o| o.unsupported_total()).sum()
    }
    /// Base to pass to the player gate for a stream from `addon_id`
    /// (`None` for public addons).
    pub fn confirmed_local_base_for(&self, addon_id: &str) -> Option<&Url> {
        self.confirmed_local_bases.get(addon_id)
    }

    /// Crate-internal access for the partial-resolution merge
    /// (`crate::wiring::merge_partial_resolution`, Team 21): a
    /// merged resolution must retain the confirmed-local bases of
    /// *both* rounds or a late-arriving local addon's streams
    /// would fail the player gate. Bases stay unexposed outside
    /// the crate — they can carry a config token in the path.
    pub(crate) fn confirmed_local_bases(&self) -> &HashMap<String, Url> {
        &self.confirmed_local_bases
    }

    /// Assemble a resolution from parts (crate-internal: the
    /// wiring merge and its tests). Production resolutions are
    /// built only by the fan-out above, gate-first.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_parts(
        requested_kind: MediaKind,
        requested_id: String,
        library_key: Option<MediaId>,
        streams: Vec<ResolvedStream>,
        outcomes: Vec<AddonQueryOutcome>,
        duplicates_removed: usize,
        confirmed_local_bases: HashMap<String, Url>,
    ) -> Self {
        Self {
            requested_kind,
            requested_id,
            library_key,
            streams,
            torrents: Vec::new(),
            outcomes,
            duplicates_removed,
            confirmed_local_bases,
        }
    }
}

// ---- Resolved subtitles --------------------------------------------------

/// One gate-passed subtitle. Fetch `url` through the hardened client
/// and hand the player a local file; never let the engine fetch it.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedSubtitle {
    pub addon_id: String,
    pub addon_name: String,
    /// Other addons that returned the same language + URL (deduped).
    pub also_from: Vec<String>,
    pub id: String,
    /// Normalized language code (see `normalize_lang`); `und`
    /// when blank or implausible. Variant subtags are preserved
    /// (`es-419`, `zh-hant`).
    pub lang: String,
    pub label: Option<String>,
    pub url: Url,
    /// Addon-declared encoding (`SubEncoding`, e.g. `CP1256`),
    /// trimmed/bounded; `None` when undeclared or implausible.
    /// Authoritative over byte/language guessing at fetch/play
    /// time (Team 13b) — half the live Arabic OpenSubtitles-v3
    /// entries declare CP1256.
    pub encoding: Option<String>,
    /// Authored frame rate × 1000 (`fpsMilli`), range-checked;
    /// feeds sync-drift presets.
    pub fps_milli: Option<u32>,
    /// Release the subtitle was authored for
    /// (`movieReleaseName`), sanitized like a label. Ranking
    /// reads kind markers from it when `label` is absent.
    pub release_name: Option<String>,
    /// The subtitle file's own name (`subtitleFileName`),
    /// sanitized like a label; the usual `.SDH.`/`.forced.`
    /// carrier.
    pub subtitle_file_name: Option<String>,
}

impl ResolvedSubtitle {
    pub fn to_addon_subtitle(&self) -> Subtitle {
        Subtitle {
            id: self.id.clone(),
            url: self.url.to_string(),
            lang: self.lang.clone(),
            label: self.label.clone(),
            encoding: self.encoding.clone(),
            fps_milli: self.fps_milli,
            release_name: self.release_name.clone(),
            subtitle_file_name: self.subtitle_file_name.clone(),
        }
    }

    /// Fill still-missing threaded fields from a deduped twin
    /// (same language + URL from another addon): the kept entry
    /// must not lose encoding/fps/release data just because the
    /// earliest source omitted it.
    fn absorb_missing_fields(&mut self, other: &ResolvedSubtitle) {
        if self.label.is_none() {
            self.label = other.label.clone();
        }
        if self.encoding.is_none() {
            self.encoding = other.encoding.clone();
        }
        if self.fps_milli.is_none() {
            self.fps_milli = other.fps_milli;
        }
        if self.release_name.is_none() {
            self.release_name = other.release_name.clone();
        }
        if self.subtitle_file_name.is_none() {
            self.subtitle_file_name = other.subtitle_file_name.clone();
        }
    }
}

impl fmt::Debug for ResolvedSubtitle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // S4: redacted origin only; addon-controlled id/label dropped.
        f.debug_struct("ResolvedSubtitle")
            .field("addon_id", &redact_text(&self.addon_id))
            .field("lang", &redact_text(&self.lang))
            .field("url", &redact_origin(&self.url))
            .finish_non_exhaustive()
    }
}

/// Result of [`MetadataService::subtitles`]: gate-passed, deduped by
/// (language, URL), sorted by language then extension-list/response order.
#[derive(Clone, PartialEq)]
pub struct SubtitleResolution {
    pub requested_kind: MediaKind,
    pub requested_id: String,
    pub library_key: Option<MediaId>,
    pub subtitles: Vec<ResolvedSubtitle>,
    pub outcomes: Vec<AddonQueryOutcome>,
    pub duplicates_removed: usize,
}

impl fmt::Debug for SubtitleResolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubtitleResolution")
            .field("requested_kind", &self.requested_kind)
            .field("requested_id", &redact_text(&self.requested_id))
            .field(
                "library_key",
                &self
                    .library_key
                    .as_ref()
                    .map(|key| redact_text(&key.to_string())),
            )
            .field("subtitles", &self.subtitles)
            .field("outcomes", &self.outcomes)
            .field("duplicates_removed", &self.duplicates_removed)
            .finish()
    }
}

impl SubtitleResolution {
    pub fn is_empty(&self) -> bool {
        self.subtitles.is_empty()
    }
    /// Distinct languages present, sorted.
    /// Addons still in flight when a soft deadline produced this
    /// partial result (empty for a complete resolution).
    pub fn pending(&self) -> impl Iterator<Item = &AddonQueryOutcome> {
        self.outcomes
            .iter()
            .filter(|o| o.status == AddonOutcomeStatus::Pending)
    }
    pub fn is_partial(&self) -> bool {
        self.pending().next().is_some()
    }
    pub fn languages(&self) -> Vec<&str> {
        let mut langs: Vec<&str> = self.subtitles.iter().map(|s| s.lang.as_str()).collect();
        langs.sort_unstable();
        langs.dedup();
        langs
    }
}

// ---- Fan-out plumbing -----------------------------------------------------

fn addon_kind(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Movie => "movie",
        MediaKind::Series | MediaKind::Episode => "series",
        MediaKind::Channel => "channel",
    }
}

/// Cache key: hashed request under the per-addon prefix the DB
/// uninstall purge matches (see module docs). No plaintext ID,
/// filename, or video hash ever lands in `cached_metadata` keys.
/// The trailing base fingerprint scopes the entry to one
/// origin+config-path (hashed), so reinstalling under a different
/// config token never serves the previous configuration's streams.
fn cache_key(
    addon_id: &str,
    base: &Url,
    resource: ResourceKind,
    kind: &str,
    request_fingerprint: &str,
) -> String {
    format!(
        "meta:v1|{}:{}|{}:{}|{}|{}",
        addon_id.len(),
        addon_id,
        resource.as_str(),
        kind,
        sha256_hex(request_fingerprint.as_bytes()),
        base_fingerprint(base)
    )
}

#[derive(Clone)]
struct PlannedQuery {
    outcome_index: usize,
    resource: ResourceKind,
    addon_id: String,
    addon_name: String,
    base: Url,
    class: TrustClass,
    client: AddonClient,
    url: Url,
    cache_key: String,
}

/// How long a fan-out holds its caller.
#[derive(Clone, Copy)]
enum Wait {
    ForAll,
    Until(Duration),
    ForPlayable,
}

/// How much longer to wait for other providers once one has offered
/// a playable copy of this height.
fn patience(resolution: u16) -> Duration {
    Duration::from_millis(match resolution {
        1080.. => 350,
        720.. => 900,
        _ => 1_500,
    })
}

/// The best height in a provider's answer that can actually be
/// played; camera copies and links to other sites do not count.
fn best_playable(payload: &serde_json::Value, local_base: Option<&Url>) -> Option<u16> {
    payload
        .get("streams")?
        .as_array()?
        .iter()
        .take(60)
        .filter_map(|entry| {
            let stream = Stream::deserialize(entry).ok()?;
            let hints = parse_hints(stream.name.as_deref(), stream.title.as_deref());
            if hints.camera_copy {
                return None;
            }
            let playable = match classify_stream_for(&stream, local_base) {
                StreamClass::Playable(_) => true,
                StreamClass::Unsupported(UnsupportedReason::Torrent) => {
                    TorrentSource::from_stream(&stream, "")
                        .is_some_and(|source| source.seed_hint != Some(0))
                }
                _ => false,
            };
            playable.then(|| hints.resolution.unwrap_or(0))
        })
        .max()
}

struct FetchedAddon {
    outcome: AddonQueryOutcome,
    /// Raw response payload when the fetch/cache succeeded.
    payload: Option<serde_json::Value>,
    /// Confirmed-local base for gating, when applicable.
    confirmed_local_base: Option<Url>,
}

impl MetadataService {
    /// Resolve playable streams for a title/episode from every
    /// enabled addon supporting `stream` for it. Only local failures
    /// (database, empty ID) return `Err`; per-addon failures land in
    /// [`StreamResolution::outcomes`].
    pub async fn streams(&self, request: &StreamRequest) -> Result<StreamResolution, ServiceError> {
        self.streams_inner(request, Wait::ForAll).await
    }

    /// Like [`Self::streams`], but returns shortly after a provider
    /// has offered something playable: other providers get a moment
    /// to offer a better copy, never more. See [`patience`].
    pub async fn streams_first(
        &self,
        request: &StreamRequest,
    ) -> Result<StreamResolution, ServiceError> {
        self.streams_inner(request, Wait::ForPlayable).await
    }

    /// Like [`Self::streams`], but returns as soon as
    /// `soft_deadline` elapses with whatever has arrived: addons
    /// still in flight are reported [`AddonOutcomeStatus::Pending`]
    /// instead of holding the screen (AGG-05 paint-early). Their
    /// requests finish in the background and are cached, so
    /// call again (or [`Self::streams`]) for the complete result
    /// and merge with `merge_late_streams`, which never reorders
    /// the already-painted rows. The per-addon hard deadline
    /// (`stream_timeout`) still applies within the soft deadline.
    pub async fn streams_partial(
        &self,
        request: &StreamRequest,
        soft_deadline: Duration,
    ) -> Result<StreamResolution, ServiceError> {
        self.streams_inner(request, Wait::Until(soft_deadline))
            .await
    }

    async fn streams_inner(
        &self,
        request: &StreamRequest,
        wait: Wait,
    ) -> Result<StreamResolution, ServiceError> {
        let external_id = request.external_id.trim();
        if external_id.is_empty() {
            return Err(ServiceError::Unsupported("empty external id".into()));
        }
        let kind = addon_kind(request.kind);
        let fetched = self
            .fan_out(ResourceKind::Stream, kind, external_id, &[], wait)
            .await?;

        let mut outcomes = Vec::with_capacity(fetched.len());
        let mut confirmed_local_bases: HashMap<String, Url> = HashMap::new();
        // (addon order, response index, stream) pre-rank/dedup.
        let mut candidates: Vec<(usize, usize, ResolvedStream)> = Vec::new();
        let mut torrents = Vec::new();
        for (addon_order, mut addon) in fetched.into_iter().enumerate() {
            if let Some(base) = &addon.confirmed_local_base {
                confirmed_local_bases
                    .entry(addon.outcome.addon_id.clone())
                    .or_insert_with(|| base.clone());
            }
            if let Some(payload) = addon.payload.take() {
                let entries = payload.get("streams").and_then(serde_json::Value::as_array);
                match entries {
                    None => {
                        addon.outcome.status = AddonOutcomeStatus::Invalid;
                        addon.outcome.message = Some("response has no streams array".into());
                    }
                    Some(entries) => {
                        addon.outcome.returned = entries.len();
                        for (index, entry) in entries.iter().enumerate() {
                            if index >= MAX_STREAMS_PER_ADDON {
                                count_unsupported(
                                    &mut addon.outcome.unsupported,
                                    UnsupportedStreamReason::OverCap,
                                );
                                continue;
                            }
                            let Ok(stream) = Stream::deserialize(entry) else {
                                count_unsupported(
                                    &mut addon.outcome.unsupported,
                                    UnsupportedStreamReason::MalformedEntry,
                                );
                                continue;
                            };
                            match classify_stream_for(&stream, addon.confirmed_local_base.as_ref())
                            {
                                StreamClass::Playable(url) => {
                                    addon.outcome.accepted += 1;
                                    candidates.push((
                                        addon_order,
                                        index,
                                        resolve_stream(&addon.outcome, stream, url, &addon),
                                    ));
                                }
                                StreamClass::External(_) => count_unsupported(
                                    &mut addon.outcome.unsupported,
                                    UnsupportedStreamReason::ExternalLink,
                                ),
                                StreamClass::Unsupported(reason) => {
                                    if matches!(reason, UnsupportedReason::Torrent) {
                                        if let Some(torrent) = TorrentSource::from_stream(
                                            &stream,
                                            &addon.outcome.addon_id,
                                        ) {
                                            torrents.push(torrent);
                                        }
                                    }
                                    count_unsupported(
                                        &mut addon.outcome.unsupported,
                                        UnsupportedStreamReason::from(&reason),
                                    );
                                }
                            }
                        }
                        addon.outcome.status = if addon.outcome.returned == 0 {
                            AddonOutcomeStatus::Empty
                        } else {
                            AddonOutcomeStatus::Ok
                        };
                    }
                }
            }
            outcomes.push(addon.outcome);
        }

        // Dedup identical gated URLs, earliest addon/response wins;
        // later sources are attributed, not silently dropped.
        let mut seen: HashMap<String, usize> = HashMap::new();
        let mut deduped: Vec<(usize, usize, ResolvedStream)> = Vec::new();
        let mut duplicates_removed = 0;
        for candidate in candidates {
            let key = candidate.2.url.to_string();
            if let Some(&kept) = seen.get(&key) {
                duplicates_removed += 1;
                let also = candidate.2.addon_id.clone();
                let kept_stream = &mut deduped[kept].2;
                if kept_stream.addon_id != also && !kept_stream.also_from.contains(&also) {
                    kept_stream.also_from.push(also);
                }
            } else {
                seen.insert(key, deduped.len());
                deduped.push(candidate);
            }
        }

        // Deterministic rank: camera copies last, resolution desc,
        // source-quality hint desc, install order, response order.
        deduped.sort_by_key(rank_key);
        torrents.sort_by_key(|source| {
            (
                source.camera_copy,
                std::cmp::Reverse(torrent_strength(source)),
                std::cmp::Reverse(source.seed_hint.unwrap_or(0)),
            )
        });
        let mut torrent_ids = HashSet::new();
        torrents.retain(|source| torrent_ids.insert((source.info_hash.clone(), source.file_index)));
        torrents.truncate(100);

        Ok(StreamResolution {
            requested_kind: request.kind,
            requested_id: external_id.to_owned(),
            library_key: request.library_key.clone(),
            streams: deduped.into_iter().map(|(_, _, s)| s).collect(),
            torrents,
            outcomes,
            duplicates_removed,
            confirmed_local_bases,
        })
    }

    /// Resolve subtitles for a title/episode from every enabled
    /// addon supporting `subtitles` for it. Same degradation and
    /// gating contract as [`Self::streams`].
    pub async fn subtitles(
        &self,
        request: &SubtitleRequest,
    ) -> Result<SubtitleResolution, ServiceError> {
        self.subtitles_inner(request, Wait::ForAll).await
    }

    /// Soft-deadline variant of [`Self::subtitles`]; see
    /// [`Self::streams_partial`] for the partial-result contract.
    pub async fn subtitles_partial(
        &self,
        request: &SubtitleRequest,
        soft_deadline: Duration,
    ) -> Result<SubtitleResolution, ServiceError> {
        self.subtitles_inner(request, Wait::Until(soft_deadline))
            .await
    }

    async fn subtitles_inner(
        &self,
        request: &SubtitleRequest,
        wait: Wait,
    ) -> Result<SubtitleResolution, ServiceError> {
        let external_id = request.external_id.trim();
        if external_id.is_empty() {
            return Err(ServiceError::Unsupported("empty external id".into()));
        }
        let kind = addon_kind(request.kind);
        // `videoID` extra (Team 13b): the protocol names it for
        // the subtitles resource (the path id is historically
        // the file hash), so an addon implementing the doc
        // literally keys off the extra, not the path. Always
        // sent; it duplicates the path id, nothing new leaks,
        // and the cache fingerprint already hashes extras.
        let mut extras: Vec<(&str, String)> = vec![("videoID", external_id.to_owned())];
        if let Some(filename) = request.filename.as_deref().filter(|v| !v.trim().is_empty()) {
            extras.push(("filename", filename.to_owned()));
        }
        if let Some(hash) = request
            .video_hash
            .as_deref()
            .filter(|v| !v.trim().is_empty())
        {
            extras.push(("videoHash", hash.to_owned()));
        }
        if let Some(size) = request.video_size {
            extras.push(("videoSize", size.to_string()));
        }
        let extras_ref: Vec<(&str, &str)> = extras.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let fetched = self
            .fan_out(
                ResourceKind::Subtitles,
                kind,
                external_id,
                &extras_ref,
                wait,
            )
            .await?;

        let mut outcomes = Vec::with_capacity(fetched.len());
        let mut candidates: Vec<(usize, usize, ResolvedSubtitle)> = Vec::new();
        for (addon_order, mut addon) in fetched.into_iter().enumerate() {
            if let Some(payload) = addon.payload.take() {
                let entries = payload
                    .get("subtitles")
                    .and_then(serde_json::Value::as_array);
                match entries {
                    None => {
                        addon.outcome.status = AddonOutcomeStatus::Invalid;
                        addon.outcome.message = Some("response has no subtitles array".into());
                    }
                    Some(entries) => {
                        addon.outcome.returned = entries.len();
                        for (index, entry) in entries.iter().enumerate() {
                            if index >= MAX_SUBTITLES_PER_ADDON {
                                count_unsupported(
                                    &mut addon.outcome.unsupported,
                                    UnsupportedStreamReason::OverCap,
                                );
                                continue;
                            }
                            let Ok(subtitle) = Subtitle::deserialize(entry) else {
                                count_unsupported(
                                    &mut addon.outcome.unsupported,
                                    UnsupportedStreamReason::MalformedEntry,
                                );
                                continue;
                            };
                            match classify_subtitle_for(
                                &subtitle,
                                addon.confirmed_local_base.as_ref(),
                            ) {
                                Ok(url) => {
                                    addon.outcome.accepted += 1;
                                    candidates.push((
                                        addon_order,
                                        index,
                                        ResolvedSubtitle {
                                            addon_id: addon.outcome.addon_id.clone(),
                                            addon_name: addon.outcome.addon_name.clone(),
                                            also_from: Vec::new(),
                                            id: subtitle.id,
                                            lang: normalize_lang(&subtitle.lang),
                                            label: sanitize_stream_label(subtitle.label),
                                            url,
                                            encoding: sanitize_subtitle_encoding(subtitle.encoding),
                                            fps_milli: sanitize_fps_milli(subtitle.fps_milli),
                                            release_name: sanitize_stream_label(
                                                subtitle.release_name,
                                            ),
                                            subtitle_file_name: sanitize_stream_label(
                                                subtitle.subtitle_file_name,
                                            ),
                                        },
                                    ));
                                }
                                Err(reason) => count_unsupported(
                                    &mut addon.outcome.unsupported,
                                    UnsupportedStreamReason::from(&reason),
                                ),
                            }
                        }
                        addon.outcome.status = if addon.outcome.returned == 0 {
                            AddonOutcomeStatus::Empty
                        } else {
                            AddonOutcomeStatus::Ok
                        };
                    }
                }
            }
            outcomes.push(addon.outcome);
        }

        // Language dedup: identical (language, URL) collapses to the
        // earliest source with attribution; distinct URLs in one
        // language are kept (sync variants are a real choice).
        let mut seen: HashMap<(String, String), usize> = HashMap::new();
        let mut deduped: Vec<(usize, usize, ResolvedSubtitle)> = Vec::new();
        let mut duplicates_removed = 0;
        for candidate in candidates {
            let key = (candidate.2.lang.clone(), candidate.2.url.to_string());
            if let Some(&kept) = seen.get(&key) {
                duplicates_removed += 1;
                let also = candidate.2.addon_id.clone();
                let kept_sub = &mut deduped[kept].2;
                if kept_sub.addon_id != also && !kept_sub.also_from.contains(&also) {
                    kept_sub.also_from.push(also);
                }
                kept_sub.absorb_missing_fields(&candidate.2);
            } else {
                seen.insert(key, deduped.len());
                deduped.push(candidate);
            }
        }
        deduped.sort_by(|a, b| {
            a.2.lang
                .cmp(&b.2.lang)
                .then(a.0.cmp(&b.0))
                .then(a.1.cmp(&b.1))
        });

        Ok(SubtitleResolution {
            requested_kind: request.kind,
            requested_id: external_id.to_owned(),
            library_key: request.library_key.clone(),
            subtitles: deduped.into_iter().map(|(_, _, s)| s).collect(),
            outcomes,
            duplicates_removed,
        })
    }

    /// Plan, cache-check, and fetch one resource from every installed
    /// addon. Outcomes are in install order regardless of completion
    /// order; payloads are raw (gating happens in the caller).
    async fn fan_out(
        &self,
        resource: ResourceKind,
        kind: &str,
        external_id: &str,
        extras: &[(&str, &str)],
        wait: Wait,
    ) -> Result<Vec<FetchedAddon>, ServiceError> {
        let now = now_secs();
        // Health snapshot for degraded gating (fails open — see
        // `crate::health`). Applied at cache-miss admission, so
        // fresh cache still serves a degraded addon.
        let health_gate = match self.lock_db() {
            Ok(db) => HealthGate::load(&db),
            Err(_) => HealthGate::default(),
        };
        let ttl_config = match resource {
            ResourceKind::Stream => self.inner.config.stream_ttl,
            ResourceKind::Subtitles => self.inner.config.subtitle_ttl,
        };
        // Fingerprint covers everything that changes the response;
        // hashed into the key, so extras never persist plaintext.
        let mut fingerprint = format!("{kind}|{external_id}");
        for (name, value) in extras {
            fingerprint.push_str(&format!("|{name}={value}"));
        }

        let mut results: Vec<Option<FetchedAddon>> = Vec::new();
        let mut planned: Vec<PlannedQuery> = Vec::new();
        for info in self.list_extensions()? {
            let outcome_index = results.len();
            results.push(None);
            let not_queried = |reason| FetchedAddon {
                outcome: AddonQueryOutcome::not_queried(
                    info.record.id.clone(),
                    info.record.name.clone(),
                    resource,
                    reason,
                ),
                payload: None,
                confirmed_local_base: None,
            };
            if !info.enabled() {
                results[outcome_index] = Some(not_queried(NotQueriedReason::Disabled));
                continue;
            }
            let Some(manifest) = &info.manifest else {
                results[outcome_index] = Some(not_queried(NotQueriedReason::NoManifest));
                continue;
            };
            if !manifest
                .resources
                .iter()
                .any(|r| r.name() == resource.as_str())
            {
                results[outcome_index] = Some(not_queried(NotQueriedReason::NoResource));
                continue;
            }
            let transport_kind = if kind == "channel"
                && !manifest.supports(resource.as_str(), kind, Some(external_id))
                && manifest.supports(resource.as_str(), "tv", Some(external_id))
            {
                "tv"
            } else {
                kind
            };
            if !manifest.supports(resource.as_str(), transport_kind, Some(external_id)) {
                results[outcome_index] = Some(not_queried(NotQueriedReason::KindOrIdNotSupported));
                continue;
            }
            let Some(base_raw) = info.record.transport_url.as_deref() else {
                results[outcome_index] = Some(not_queried(NotQueriedReason::NoTransportUrl));
                continue;
            };
            let (base, class) = match validate_addon_base(base_raw) {
                Ok(pair) => pair,
                Err(_) => {
                    results[outcome_index] =
                        Some(not_queried(NotQueriedReason::InvalidTransportUrl));
                    continue;
                }
            };
            let client = match self.inner.client_for_base(&base, class) {
                Ok(client) => client,
                Err(e) => {
                    let mut fetched = not_queried(NotQueriedReason::InvalidTransportUrl);
                    fetched.outcome.message = Some(redact_text(&e.to_string()));
                    results[outcome_index] = Some(fetched);
                    continue;
                }
            };
            let url = match resource {
                ResourceKind::Stream => stream_url(&base, transport_kind, external_id),
                ResourceKind::Subtitles => {
                    subtitles_url_with_extra(&base, transport_kind, external_id, extras)
                }
            };
            planned.push(PlannedQuery {
                outcome_index,
                resource,
                addon_id: info.record.id.clone(),
                addon_name: info.record.name.clone(),
                cache_key: cache_key(
                    &info.record.id,
                    &base,
                    resource,
                    transport_kind,
                    &fingerprint,
                ),
                base,
                class,
                client,
                url,
            });
        }

        // Cache-first: fresh entries resolve with no network task.
        let mut misses: Vec<PlannedQuery> = Vec::new();
        {
            let db = self.lock_db()?;
            for query in planned {
                let cached = db.get_cached_metadata(&query.cache_key, now).ok().flatten();
                match cached {
                    Some(payload) => {
                        let index = query.outcome_index;
                        results[index] = Some(fetched_ok(query, payload, true));
                    }
                    // Degraded + cooling down: named not-queried
                    // outcome, no network, no new failure recorded.
                    // A probe-due degraded addon falls through as
                    // this fan-out's single query for it.
                    None if health_gate.decision(&query.addon_id, now) == GateDecision::Skip => {
                        let index = query.outcome_index;
                        results[index] =
                            Some(fetched_not_queried(query, NotQueriedReason::Degraded));
                    }
                    None => misses.push(query),
                }
            }
        }

        // Bounded fan-out with a per-addon deadline.
        if !misses.is_empty() {
            let timeout = match resource {
                ResourceKind::Stream => self.inner.config.stream_timeout,
                // Nobody waits for subtitles as long as for the video itself.
                ResourceKind::Subtitles => self.inner.config.stream_timeout.min(SUBTITLE_TIMEOUT),
            };
            // Deprioritize degraded addons: recovery probes spawn
            // after every healthy query (stable sort; outcome
            // order is by index regardless).
            misses.sort_by_key(|query| {
                health_gate.decision(&query.addon_id, now) == GateDecision::Probe
            });
            // One deadline for the whole fan-out, starting now:
            // queueing for a permit counts against it (see module
            // docs), so total latency stays bounded by `timeout`
            // however many addons are installed. The caller may be
            // released before this hard deadline.
            let start = tokio::time::Instant::now();
            let deadline = start + timeout;
            // When to stop holding the caller, if anything says so yet.
            let mut release = match wait {
                Wait::Until(soft) => Some(start + soft),
                Wait::ForAll | Wait::ForPlayable => None,
            };
            let hurry = |fetched: &FetchedAddon| {
                if !matches!(wait, Wait::ForPlayable) {
                    return None;
                }
                let best = best_playable(
                    fetched.payload.as_ref()?,
                    fetched.confirmed_local_base.as_ref(),
                )?;
                Some(tokio::time::Instant::now() + patience(best))
            };
            for cached in results.iter().flatten() {
                if hurry(cached).is_some() {
                    // The others were asked back then, and had their time.
                    release = Some(start + Duration::from_millis(40));
                }
            }
            // One recorded health outcome per queried addon.
            let mut health = OutcomeCollector::default();
            let mut set = JoinSet::new();
            let mut by_index = HashMap::new();
            for query in misses {
                let service = self.clone();
                let task = query.clone();
                by_index.insert(query.outcome_index, query);
                set.spawn(async move { service.ask(task, deadline, ttl_config).await });
            }
            loop {
                let joined = match release {
                    Some(at) => match tokio::time::timeout_at(at, set.join_next()).await {
                        Ok(joined) => joined,
                        Err(_elapsed) => {
                            // Name the pending addons instead of
                            // holding the screen. They keep going, so
                            // that the next call finds their answers.
                            for (index, query) in by_index.drain() {
                                results[index] = Some(fetched_pending(query));
                            }
                            let service = self.clone();
                            tokio::spawn(async move {
                                let mut late = OutcomeCollector::default();
                                while let Some(joined) = set.join_next().await {
                                    if let Ok(answer) = joined {
                                        answer.note(&mut late, timeout);
                                    }
                                }
                                service.record_health(late);
                            });
                            break;
                        }
                    },
                    None => set.join_next().await,
                };
                let Some(joined) = joined else { break };
                let answer = match joined {
                    Ok(answer) => answer,
                    Err(e) => {
                        tracing::warn!(
                            error = %redact_text(&e.to_string()),
                            "stream fan-out task failed to join"
                        );
                        continue;
                    }
                };
                let index = answer.query.outcome_index;
                by_index.remove(&index);
                let fetched = answer.note(&mut health, timeout);
                release = [release, hurry(&fetched)].into_iter().flatten().min();
                results[index] = Some(fetched);
            }
            // Completed queries only; pending ones note their own.
            self.record_health(health);
        }

        Ok(results.into_iter().flatten().collect())
    }

    /// One provider, one question. Two callers asking the same thing
    /// at the same time (the details page preparing, then Play) share
    /// one request: the second finds the first one's answer saved.
    async fn ask(
        &self,
        query: PlannedQuery,
        deadline: tokio::time::Instant,
        ttl_config: Duration,
    ) -> Answer {
        // Whether the fetch actually started: a query cut
        // off while queued for a permit records no timeout
        // against the addon (queue starvation is ours).
        let mut started = false;
        let result = tokio::time::timeout_at(deadline, async {
            let gate = self.inflight_gate(&query.cache_key);
            let _leader = gate.gate.lock().await;
            let saved = self
                .lock_db()
                .ok()
                .and_then(|db| db.get_cached_metadata(&query.cache_key, now_secs()).ok()?);
            if let Some(payload) = saved {
                return Ok((payload, true));
            }
            let _permit = self.inner.semaphore.acquire().await;
            started = true;
            let payload =
                fetch_addon_json_retrying(&query.client, &query.url, query.class, deadline).await?;
            // Saved before the gate opens, for whoever waits behind it.
            self.save_answer(&query, &payload, ttl_config);
            Ok((payload, false))
        })
        .await;
        Answer {
            query,
            started,
            result: result.map_err(|_elapsed| ()),
        }
    }

    fn save_answer(&self, query: &PlannedQuery, payload: &serde_json::Value, ttl: Duration) {
        let max_age = payload
            .get("cacheMaxAge")
            .and_then(serde_json::Value::as_u64);
        let ttl = effective_ttl(ttl, max_age);
        // Only payloads with the expected shape: a wrong-shaped
        // response must not pin the addon to Invalid for the whole
        // TTL. "No sources" is often a provider's bad moment, and
        // remembering it would make "Try again" pointless.
        let empty = query.resource == ResourceKind::Stream
            && payload["streams"].as_array().is_some_and(Vec::is_empty);
        if ttl == 0 || empty || !right_shape(query.resource, payload) {
            return;
        }
        if let Ok(db) = self.lock_db() {
            let now = now_secs();
            let _ = db.put_cached_metadata(&query.cache_key, payload, now, expiry(now, ttl));
        }
    }

    /// Best-effort.
    fn record_health(&self, collector: OutcomeCollector) {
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
}

const SUBTITLE_TIMEOUT: Duration = Duration::from_secs(6);

fn right_shape(resource: ResourceKind, payload: &serde_json::Value) -> bool {
    payload
        .get(match resource {
            ResourceKind::Stream => "streams",
            ResourceKind::Subtitles => "subtitles",
        })
        .is_some_and(serde_json::Value::is_array)
}

/// What came of asking one provider.
struct Answer {
    query: PlannedQuery,
    started: bool,
    result: Result<Result<(serde_json::Value, bool), AddonError>, ()>,
}

impl Answer {
    fn note(self, health: &mut OutcomeCollector, timeout: Duration) -> FetchedAddon {
        let query = self.query;
        match self.result {
            Err(()) => {
                if self.started {
                    health.note(
                        &query.addon_id,
                        HealthOutcome::Failure(ExtensionErrorKind::Timeout),
                    );
                }
                fetched_failed(
                    query,
                    AddonOutcomeStatus::Timeout,
                    format!("no response within {timeout:?}"),
                )
            }
            Ok(Ok((payload, saved))) => {
                // A wrong-shaped payload is an invalid-response
                // failure, not a success, even though the transport
                // answered.
                if !saved {
                    health.note(
                        &query.addon_id,
                        if right_shape(query.resource, &payload) {
                            HealthOutcome::Success
                        } else {
                            HealthOutcome::Failure(ExtensionErrorKind::InvalidResponse)
                        },
                    );
                }
                fetched_ok(query, payload, saved)
            }
            Ok(Err(error)) => {
                // Closed kind only; error text stays in the
                // (redacted) outcome message, never health.
                health.note(&query.addon_id, HealthOutcome::Failure(error_kind(&error)));
                let (status, message) = classify_addon_error(&error);
                fetched_failed(query, status, message)
            }
        }
    }
}

fn fetched_ok(query: PlannedQuery, payload: serde_json::Value, from_cache: bool) -> FetchedAddon {
    FetchedAddon {
        outcome: AddonQueryOutcome {
            addon_id: query.addon_id,
            addon_name: query.addon_name,
            resource: query.resource,
            queried: true,
            from_cache,
            // Provisional; the caller refines to Ok/Empty/Invalid
            // once it has inspected the payload shape.
            status: AddonOutcomeStatus::Ok,
            returned: 0,
            accepted: 0,
            unsupported: Vec::new(),
            message: None,
        },
        payload: Some(payload),
        confirmed_local_base: (query.class == TrustClass::ConfirmedLocal).then_some(query.base),
    }
}

/// A planned query the health gate kept off the network.
fn fetched_not_queried(query: PlannedQuery, reason: NotQueriedReason) -> FetchedAddon {
    let mut fetched = fetched_ok(query, serde_json::Value::Null, false);
    fetched.payload = None;
    fetched.outcome.queried = false;
    fetched.outcome.status = AddonOutcomeStatus::Unsupported(reason);
    fetched.outcome.message = None;
    fetched
}

fn fetched_pending(query: PlannedQuery) -> FetchedAddon {
    let mut fetched = fetched_ok(query, serde_json::Value::Null, false);
    fetched.payload = None;
    fetched.outcome.status = AddonOutcomeStatus::Pending;
    fetched.outcome.message = Some("still loading".into());
    fetched
}

fn fetched_failed(
    query: PlannedQuery,
    status: AddonOutcomeStatus,
    message: String,
) -> FetchedAddon {
    let mut fetched = fetched_ok(query, serde_json::Value::Null, false);
    fetched.payload = None;
    fetched.outcome.status = status;
    fetched.outcome.message = Some(redact_text(&message));
    fetched
}

/// Map a transport error onto the outcome taxonomy. Messages are
/// redacted and URL-free at construction in `lighthouse-addon`; redact
/// again at this boundary.
fn classify_addon_error(error: &AddonError) -> (AddonOutcomeStatus, String) {
    match error {
        AddonError::HttpStatus(status) => {
            (AddonOutcomeStatus::Http(*status), format!("HTTP {status}"))
        }
        AddonError::Http(http) if http.kind() == HttpErrorKind::Timeout => {
            (AddonOutcomeStatus::Timeout, "request timed out".into())
        }
        AddonError::Http(http) => (AddonOutcomeStatus::Network, redact_text(http.message())),
        AddonError::InvalidJson(_) => (
            AddonOutcomeStatus::Invalid,
            "response was not valid JSON".into(),
        ),
        AddonError::ResponseTooLarge => (AddonOutcomeStatus::Invalid, "response too large".into()),
        AddonError::Egress(_) => (
            AddonOutcomeStatus::Invalid,
            "response refused by network policy".into(),
        ),
        other => (AddonOutcomeStatus::Invalid, redact_text(&other.to_string())),
    }
}

/// Bidi controls that must never reach a display label (I-2): the
/// embedding/override set U+202A..=U+202E, the isolates
/// U+2066..=U+2069, LRM/RLM (U+200E/U+200F) and ALM (U+061C). A
/// hostile addon can use them to make a stream/subtitle label read
/// as a different string than it contains, in the picker where the
/// user decides what to play. ZWNJ/ZWJ (U+200C/U+200D) are *not*
/// banned: they are load-bearing in Arabic/Persian words.
fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{061c}'
    )
}

/// Strip bidi controls from an untrusted display label and cap it
/// at [`MAX_STREAM_LABEL_CHARS`] chars (stripping first, so banned
/// chars don't eat into the cap). A label left blank drops to
/// `None` so display falls back (addon name / language) instead of
/// rendering an empty row. Clean, in-cap labels pass through
/// untouched — no trimming, no other rewriting.
fn sanitize_stream_label(label: Option<String>) -> Option<String> {
    let label = label?;
    let cleaned =
        if label.chars().count() <= MAX_STREAM_LABEL_CHARS && !label.chars().any(is_bidi_control) {
            label
        } else {
            label
                .chars()
                .filter(|c| !is_bidi_control(*c))
                .take(MAX_STREAM_LABEL_CHARS)
                .collect()
        };
    (!cleaned.trim().is_empty()).then_some(cleaned)
}

/// Bound an addon-declared `SubEncoding` to a plausible codepage
/// name (`UTF-8`, `CP1256`, `GB18030`, `Unknown|0`, `MacRoman`).
/// Anything longer or carrying other characters is not an
/// encoding name and is dropped, not guessed at downstream.
fn sanitize_subtitle_encoding(encoding: Option<String>) -> Option<String> {
    let encoding = encoding?;
    let trimmed = encoding.trim();
    (!trimmed.is_empty()
        && trimmed.len() <= 32
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '|' | '.')))
    .then(|| trimmed.to_owned())
}

/// Range-check `fpsMilli`: 1–120 fps covers every authored rate
/// (live: 23976…50000) and rejects sentinel/garbage values that
/// would poison a sync-drift preset.
fn sanitize_fps_milli(fps_milli: Option<u32>) -> Option<u32> {
    fps_milli.filter(|fps| (1_000..=120_000).contains(fps))
}

/// Normalize an addon-declared subtitle language for identity,
/// ranking, display, and fetch hints: trimmed, lowercased,
/// `_` folded to `-` so `ES_419` and `es-419` are one track
/// identity (variant subtags preserved). Anything that is not
/// a plausible tag — blank, overlong, control/bidi characters,
/// empty subtags, a numeric primary — becomes `und`: the
/// subtitle stays usable (its declared encoding still
/// forwards), but addon-controlled bulk or spoofing characters
/// never reach the picker, dedup keys, or `languages()`.
/// Language *names* some addons send (`english`, `castilian`)
/// are plausible tags here and canonicalize in ranking.
fn normalize_lang(lang: &str) -> String {
    let lang = lang.trim().to_ascii_lowercase().replace('_', "-");
    let plausible = lang.len() <= 35
        && lang
            .split('-')
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric()))
        && lang.chars().next().is_some_and(|c| c.is_ascii_alphabetic());
    if plausible {
        lang
    } else {
        "und".into()
    }
}

/// Build a [`ResolvedStream`] from a gate-passed addon stream,
/// gating its embedded subtitles on the way.
fn resolve_stream(
    outcome: &AddonQueryOutcome,
    stream: Stream,
    url: Url,
    addon: &FetchedAddon,
) -> ResolvedStream {
    // Sanitize display labels before anything reads them (I-2):
    // badge hints parse the cleaned, capped text, never the raw
    // addon string.
    let name = sanitize_stream_label(stream.name);
    let title = sanitize_stream_label(stream.title);
    let description = sanitize_stream_label(stream.description);
    let hints = parse_hints(name.as_deref(), title.as_deref());
    let mut badges = hints.badges;
    if let Some(container) = container_badge(stream.behavior_hints.filename.as_deref(), url.path())
    {
        badges.push(StreamBadge::Container(container));
    }
    if let Some(size) = stream.behavior_hints.video_size.filter(|s| *s > 0) {
        badges.push(StreamBadge::Size(format_size(size)));
    } else if let Some(size) = hints.size_bytes {
        badges.push(StreamBadge::Size(format_size(size)));
    }
    badges.push(StreamBadge::Seekability(Seekability::Unknown));

    let mut embedded: Vec<ResolvedSubtitle> = Vec::new();
    let mut rejected = 0;
    let mut seen_urls: HashSet<String> = HashSet::new();
    for subtitle in &stream.subtitles {
        match classify_subtitle_for(subtitle, addon.confirmed_local_base.as_ref()) {
            Ok(sub_url) if seen_urls.insert(sub_url.to_string()) => {
                embedded.push(ResolvedSubtitle {
                    addon_id: outcome.addon_id.clone(),
                    addon_name: outcome.addon_name.clone(),
                    also_from: Vec::new(),
                    id: subtitle.id.clone(),
                    lang: normalize_lang(&subtitle.lang),
                    label: sanitize_stream_label(subtitle.label.clone()),
                    url: sub_url,
                    encoding: sanitize_subtitle_encoding(subtitle.encoding.clone()),
                    fps_milli: sanitize_fps_milli(subtitle.fps_milli),
                    release_name: sanitize_stream_label(subtitle.release_name.clone()),
                    subtitle_file_name: sanitize_stream_label(subtitle.subtitle_file_name.clone()),
                });
            }
            Ok(_) => {}
            Err(_) => rejected += 1,
        }
    }
    embedded.sort_by(|a, b| a.lang.cmp(&b.lang));

    ResolvedStream {
        addon_id: outcome.addon_id.clone(),
        addon_name: outcome.addon_name.clone(),
        also_from: Vec::new(),
        name,
        title,
        description,
        url,
        resolution: hints.resolution,
        badges,
        seekability: Seekability::Unknown,
        binge_group: stream.behavior_hints.binge_group,
        filename: stream.behavior_hints.filename,
        video_hash: stream.behavior_hints.video_hash,
        video_size: stream.behavior_hints.video_size,
        not_web_ready: stream.behavior_hints.not_web_ready,
        proxy_headers: stream.behavior_hints.proxy_headers,
        embedded_subtitles: embedded,
        rejected_embedded_subtitles: rejected,
    }
}

// ---- Conservative label parsing + ranking ---------------------------------

pub(crate) struct LabelHints {
    pub(crate) resolution: Option<u16>,
    pub(crate) badges: Vec<StreamBadge>,
    /// Camera-copy source (CAM/HDCAM/TELESYNC/HDTS): ranked last.
    pub(crate) camera_copy: bool,
    /// Source-quality hint score; higher is better. Hints only.
    pub(crate) quality: i32,
    pub(crate) size_bytes: Option<u64>,
}

/// Parse name+title with exact-token matching. Deliberately
/// conservative: `HDRip` ≠ HDR, `1080` alone ≠ 1080p, `DVDRip` ≠
/// Dolby Vision. A missed badge is fine; a wrong one is not.
pub(crate) fn parse_hints(name: Option<&str>, title: Option<&str>) -> LabelHints {
    let text =
        format!("{} {}", name.unwrap_or_default(), title.unwrap_or_default()).to_ascii_uppercase();
    let tokens: HashSet<&str> = text
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '+')
        .filter(|t| !t.is_empty())
        .collect();
    let has = |token: &str| tokens.contains(token);

    let mut badges = Vec::new();
    let (resolution, resolution_label) = if has("2160P") {
        (Some(2160), Some("2160p"))
    } else if has("4K") || has("UHD") {
        (Some(2160), Some("4K"))
    } else if has("1440P") {
        (Some(1440), Some("1440p"))
    } else if has("1080P") {
        (Some(1080), Some("1080p"))
    } else if has("720P") {
        (Some(720), Some("720p"))
    } else if has("576P") {
        (Some(576), Some("576p"))
    } else if has("480P") {
        (Some(480), Some("480p"))
    } else if has("360P") {
        (Some(360), Some("360p"))
    } else if has("240P") {
        (Some(240), Some("240p"))
    } else {
        (None, None)
    };
    if let Some(label) = resolution_label {
        badges.push(StreamBadge::Resolution(label.into()));
    }
    if has("HDR10+") || text.contains("HDR10+") {
        badges.push(StreamBadge::Hdr10Plus);
    } else if has("HDR") || has("HDR10") {
        badges.push(StreamBadge::Hdr);
    }
    if has("DV") || has("DOVI") || text.contains("DOLBY VISION") {
        badges.push(StreamBadge::DolbyVision);
    }
    if has("AV1") {
        badges.push(StreamBadge::VideoCodec("AV1"));
    } else if has("HEVC") || has("X265") || has("H265") || text.contains("H.265") {
        badges.push(StreamBadge::VideoCodec("HEVC"));
    } else if has("AVC") || has("X264") || has("H264") || text.contains("H.264") {
        badges.push(StreamBadge::VideoCodec("H.264"));
    }
    if has("ATMOS") {
        badges.push(StreamBadge::Audio("Atmos"));
    } else if has("TRUEHD") || text.contains("TRUE HD") {
        badges.push(StreamBadge::Audio("TrueHD"));
    } else if text.contains("DTS-HD") || text.contains("DTS HD") {
        badges.push(StreamBadge::Audio("DTS-HD"));
    } else if has("DTS") {
        badges.push(StreamBadge::Audio("DTS"));
    } else if has("EAC3") || has("DDP") {
        badges.push(StreamBadge::Audio("Dolby Digital+"));
    } else if has("AC3") {
        badges.push(StreamBadge::Audio("AC3"));
    } else if has("AAC") {
        badges.push(StreamBadge::Audio("AAC"));
    }

    let camera_copy = has("CAM") || has("HDCAM") || has("TELESYNC") || has("HDTS");
    let quality = if camera_copy {
        -50
    } else if has("REMUX") {
        40
    } else if has("BLURAY") || has("BDRIP") || text.contains("BLU-RAY") {
        35
    } else if text.contains("WEB-DL") || text.contains("WEB DL") || has("WEBDL") {
        30
    } else if has("WEBRIP") || text.contains("WEB-RIP") {
        25
    } else if has("HDTV") {
        15
    } else if has("DVDRIP") {
        10
    } else {
        0
    };

    LabelHints {
        resolution,
        badges,
        camera_copy,
        quality,
        size_bytes: parse_size(&text),
    }
}

/// First plausible `1.4 GB` / `700 MB` in the label, as bytes.
fn parse_size(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            let number: f64 = text[start..i].parse().ok()?;
            let rest = text[i..].trim_start();
            let (multiplier, _) = if rest.starts_with("GB") || rest.starts_with("GIB") {
                (1_000_000_000f64, 2)
            } else if rest.starts_with("MB") || rest.starts_with("MIB") {
                (1_000_000f64, 2)
            } else {
                continue;
            };
            let size = number * multiplier;
            if size > 0.0 && size < 500_000_000_000.0 {
                return Some(size as u64);
            }
        } else {
            i += 1;
        }
    }
    None
}

fn format_size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1_000_000_000.0)
    } else {
        format!("{:.0} MB", bytes as f64 / 1_000_000.0)
    }
}

fn container_badge(filename: Option<&str>, url_path: &str) -> Option<&'static str> {
    let ext = filename
        .and_then(|f| f.rsplit('.').next())
        .filter(|e| !e.is_empty() && e.len() <= 5)
        .map(str::to_ascii_lowercase)
        .or_else(|| {
            url_path
                .rsplit('.')
                .next()
                .filter(|e| !e.is_empty() && e.len() <= 5 && !e.contains('/'))
                .map(str::to_ascii_lowercase)
        })?;
    match ext.as_str() {
        "mkv" => Some("MKV"),
        "mp4" | "m4v" => Some("MP4"),
        "webm" => Some("WebM"),
        "m3u8" => Some("HLS"),
        "mov" => Some("MOV"),
        "avi" => Some("AVI"),
        "ts" => Some("TS"),
        _ => None,
    }
}

/// Sort key for one candidate: camera copies last, resolution desc,
/// quality desc, then extension list order, then response order.
/// Recomputed
/// from labels so ranking is a pure function of the stream + order.
fn rank_key(
    candidate: &(usize, usize, ResolvedStream),
) -> (
    bool,
    std::cmp::Reverse<u16>,
    std::cmp::Reverse<i32>,
    usize,
    usize,
) {
    let (addon_order, index, stream) = candidate;
    let hints = parse_hints(stream.name.as_deref(), stream.title.as_deref());
    (
        hints.camera_copy,
        std::cmp::Reverse(stream.resolution.unwrap_or(0)),
        std::cmp::Reverse(hints.quality),
        *addon_order,
        *index,
    )
}

/// How well a torrent is likely to start and play. A swarm large enough
/// to stream from comes first; among those, picture quality. 4K stands
/// behind 1080p, because it needs several times the data before it starts.
fn torrent_strength(source: &TorrentSource) -> (u8, u8) {
    let swarm = match source.seed_hint {
        Some(0) => 0,
        None | Some(1..=4) => 1,
        Some(5..=19) => 2,
        Some(_) => 3,
    };
    let picture = match source.resolution {
        Some(1080 | 1440) => 4,
        Some(1441..) => 3,
        Some(720..=1079) => 2,
        None => 1,
        Some(_) => 0,
    };
    (swarm, picture)
}

/// How long a stream/subtitle fan-out may take one addon, exposed
/// for UI copy ("gave up after 5s"). Mirrors the config default.
pub const DEFAULT_STREAM_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::MetadataServiceConfig;
    use lighthouse_db::Database;
    use std::collections::HashMap as StdHashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Minimal fixture server with per-route delay (the shared
    /// `test_support` server has none, and timeout behaviour is the
    /// point here). Invented addons only, loopback only.
    #[derive(Clone)]
    struct Route {
        status: u16,
        body: String,
        delay: Duration,
    }
    impl Route {
        fn json(body: impl Into<String>) -> Self {
            Self {
                status: 200,
                body: body.into(),
                delay: Duration::ZERO,
            }
        }
        fn slow(body: impl Into<String>, delay: Duration) -> Self {
            Self {
                status: 200,
                body: body.into(),
                delay,
            }
        }
        fn status(status: u16) -> Self {
            Self {
                status,
                body: "fixture error".into(),
                delay: Duration::ZERO,
            }
        }
    }

    struct Server {
        base: String,
        routes: Arc<Mutex<StdHashMap<String, Route>>>,
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl Server {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let routes: Arc<Mutex<StdHashMap<String, Route>>> = Arc::default();
            let requests: Arc<Mutex<Vec<String>>> = Arc::default();
            {
                let (routes, requests) = (routes.clone(), requests.clone());
                tokio::spawn(async move {
                    loop {
                        let Ok((mut socket, _)) = listener.accept().await else {
                            break;
                        };
                        let (routes, requests) = (routes.clone(), requests.clone());
                        tokio::spawn(async move {
                            let mut buf = Vec::new();
                            let mut chunk = [0u8; 1024];
                            while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 65536 {
                                match socket.read(&mut chunk).await {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                                }
                            }
                            let text = String::from_utf8_lossy(&buf);
                            let path = text
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/")
                                .to_owned();
                            requests.lock().unwrap().push(path.clone());
                            let route = routes
                                .lock()
                                .unwrap()
                                .get(&path)
                                .cloned()
                                .unwrap_or_else(|| Route::status(404));
                            if !route.delay.is_zero() {
                                tokio::time::sleep(route.delay).await;
                            }
                            let head = format!(
                                "HTTP/1.1 {} Fixture\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                                route.status,
                                route.body.len()
                            );
                            let _ = socket.write_all(head.as_bytes()).await;
                            let _ = socket.write_all(route.body.as_bytes()).await;
                            let _ = socket.shutdown().await;
                        });
                    }
                });
            }
            Self {
                base: format!("http://{addr}"),
                routes,
                requests,
            }
        }
        fn set(&self, path: &str, route: Route) {
            self.routes.lock().unwrap().insert(path.to_owned(), route);
        }
        fn url(&self, path: &str) -> String {
            format!("{}{path}", self.base)
        }
        fn hits(&self, needle: &str) -> usize {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.contains(needle))
                .count()
        }
        fn paths(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
        /// Install an invented addon under `/<slug>` with the given
        /// resources JSON fragment.
        fn addon(&self, slug: &str, resources: &str) {
            self.set(
                &format!("/{slug}/manifest.json"),
                Route::json(format!(
                    r#"{{"id":"org.example.fixture-{slug}","version":"1.0.0",
                        "name":"Fixture {slug} (test only)",
                        "resources":{resources},"types":["movie","series"],
                        "idPrefixes":["tt"],"catalogs":[]}}"#
                )),
            );
        }
    }

    fn service() -> MetadataService {
        MetadataService::new(Database::open_in_memory().unwrap()).unwrap()
    }

    #[test]
    fn s4_debug_of_resolution_stream_and_outcome_redacts_secrets() {
        const TOKEN: &str = "SECRETTOKEN1234567890";
        let stream = ResolvedStream {
            addon_id: format!("org.example.{TOKEN}"),
            addon_name: format!("Addon {TOKEN}"),
            also_from: vec![format!("org.example.{TOKEN}")],
            name: Some(format!(
                "1080p {TOKEN} https://cdn.example.org/{TOKEN}/a.mkv"
            )),
            title: Some(format!("Title {TOKEN}")),
            description: Some(format!("Desc {TOKEN}")),
            url: Url::parse(&format!(
                "https://{TOKEN}.cdn.example.org/{TOKEN}/a.mkv?sig={TOKEN}"
            ))
            .unwrap(),
            resolution: Some(1080),
            badges: vec![StreamBadge::Resolution(TOKEN.to_owned())],
            seekability: Seekability::Unknown,
            binge_group: Some(TOKEN.to_owned()),
            filename: Some(format!("{TOKEN}.mkv")),
            video_hash: Some(TOKEN.to_owned()),
            video_size: Some(1),
            not_web_ready: false,
            proxy_headers: None,
            embedded_subtitles: vec![ResolvedSubtitle {
                addon_id: format!("org.example.{TOKEN}"),
                addon_name: format!("Addon {TOKEN}"),
                also_from: Vec::new(),
                id: TOKEN.to_owned(),
                lang: TOKEN.to_owned(),
                label: Some(TOKEN.to_owned()),
                encoding: None,
                fps_milli: None,
                release_name: None,
                subtitle_file_name: None,
                url: Url::parse(&format!("https://{TOKEN}.cdn.example.org/{TOKEN}/en.srt"))
                    .unwrap(),
            }],
            rejected_embedded_subtitles: 0,
        };
        let outcome = AddonQueryOutcome {
            addon_id: format!("org.example.{TOKEN}"),
            addon_name: format!("Addon {TOKEN}"),
            resource: ResourceKind::Stream,
            queried: true,
            from_cache: false,
            status: AddonOutcomeStatus::Network,
            returned: 0,
            accepted: 0,
            unsupported: Vec::new(),
            message: Some(format!(
                "failed https://addons.example.org/{TOKEN}/manifest.json"
            )),
        };
        let mut bases = HashMap::new();
        bases.insert(
            format!("org.example.{TOKEN}"),
            Url::parse(&format!("http://127.0.0.1:7000/{TOKEN}")).unwrap(),
        );
        let resolution = StreamResolution {
            requested_kind: MediaKind::Movie,
            requested_id: format!("tt1 {TOKEN}"),
            library_key: None,
            torrents: Vec::new(),
            streams: vec![stream],
            outcomes: vec![outcome],
            duplicates_removed: 0,
            confirmed_local_bases: bases,
        };
        let debug = format!("{resolution:?}");
        assert!(
            !debug
                .to_ascii_lowercase()
                .contains(&TOKEN.to_ascii_lowercase()),
            "StreamResolution Debug leaked secret: {debug}"
        );
        assert!(debug.contains("cdn.example.org"), "{debug}");
        assert!(debug.contains("127.0.0.1"), "{debug}");
    }

    #[test]
    fn resolve_stream_strips_bidi_controls_and_caps_labels() {
        // I-2: every bidi embedding/override (U+202A..=202E), isolate
        // (U+2066..=2069), LRM/RLM (U+200E/U+200F) and ALM (U+061C)
        // must vanish from untrusted display labels, while ZWNJ/ZWJ
        // (U+200C/U+200D, load-bearing in Arabic/Persian words) stay.
        const BANNED: &str =
            "\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}\u{200e}\u{200f}\u{61c}";
        let outcome = AddonQueryOutcome {
            addon_id: "org.example.fixture".into(),
            addon_name: "Fixture".into(),
            resource: ResourceKind::Stream,
            queried: true,
            from_cache: false,
            status: AddonOutcomeStatus::Ok,
            returned: 1,
            accepted: 1,
            unsupported: Vec::new(),
            message: None,
        };
        let addon = FetchedAddon {
            outcome: outcome.clone(),
            payload: None,
            confirmed_local_base: None,
        };
        let stream = Stream {
            name: Some(format!("Safe{BANNED}exe\u{200c}gpj\u{200d} 1080p")),
            // Banned chars must not eat into the cap: 600 kept chars
            // truncate to exactly the 512-char label cap.
            title: Some(format!("{BANNED}{}", "T".repeat(600))),
            description: Some(format!("Desc{BANNED}ription")),
            subtitles: vec![Subtitle {
                id: "ar1".into(),
                url: "https://cdn.example.org/ar.srt".into(),
                lang: "ara".into(),
                label: Some(format!("العربية{BANNED}{}", "L".repeat(600))),
                encoding: Some("CP1256".into()),
                fps_milli: Some(23976),
                release_name: Some(format!("Release{BANNED}Name")),
                subtitle_file_name: Some("ar.SDH.srt".into()),
            }],
            ..Stream::default()
        };
        let resolved = resolve_stream(
            &outcome,
            stream,
            Url::parse("https://cdn.example.org/movie.mkv").unwrap(),
            &addon,
        );
        assert_eq!(
            resolved.name.as_deref(),
            Some("Safeexe\u{200c}gpj\u{200d} 1080p")
        );
        assert_eq!(resolved.title.as_deref(), Some("T".repeat(512).as_str()));
        assert_eq!(resolved.description.as_deref(), Some("Description"));
        let label = resolved.embedded_subtitles[0].label.as_deref().unwrap();
        assert_eq!(label.chars().count(), 512);
        assert!(label.starts_with("العربية"), "{label}");
        assert!(
            !label.chars().any(|c| BANNED.contains(c)),
            "bidi control survived in subtitle label"
        );
        // Team 13b: stream-attached subtitles thread the same
        // fields, release name bidi-sanitized like a label.
        let embedded = &resolved.embedded_subtitles[0];
        assert_eq!(embedded.encoding.as_deref(), Some("CP1256"));
        assert_eq!(embedded.fps_milli, Some(23976));
        assert_eq!(embedded.release_name.as_deref(), Some("ReleaseName"));
        assert_eq!(embedded.subtitle_file_name.as_deref(), Some("ar.SDH.srt"));

        // A label that is nothing but bidi controls drops to None so
        // display falls back to the addon name, not a blank row.
        let stream = Stream {
            name: Some(BANNED.to_owned()),
            title: Some(BANNED.to_owned()),
            ..Stream::default()
        };
        let resolved = resolve_stream(
            &outcome,
            stream,
            Url::parse("https://cdn.example.org/movie.mkv").unwrap(),
            &addon,
        );
        assert_eq!(resolved.name, None);
        assert_eq!(resolved.title, None);
        assert_eq!(resolved.display_name(), "Fixture");
    }

    #[tokio::test]
    async fn fan_out_gates_ranks_dedups_and_attributes() {
        let server = Server::start().await;
        // A: stream+subtitles, mixed playable/unsupported/external.
        server.addon(
            "a",
            r#"["catalog",{"name":"stream","types":["movie","series"]},"subtitles"]"#,
        );
        server.set(
            "/a/stream/series/tt0000010:1:2.json",
            Route::json(format!(
                r#"{{"streams":[
                  {{"url":"{base}/media/ep-720.mkv","name":"Fixture 720p WEB-DL"}},
                  {{"url":"{base}/media/ep-2160.mkv","name":"Fixture 2160p HDR10+ DV AV1 Atmos",
                    "title":"Fixture.Show.S01E02.2160p.WEB-DL 8.4 GB",
                    "behaviorHints":{{"bingeGroup":"fixture-a","filename":"ep-2160.mkv","videoSize":8400000000}},
                    "subtitles":[
                      {{"id":"en1","url":"{base}/subs/en.srt","lang":"ENG","label":"English"}},
                      {{"id":"lan","url":"https://192.168.1.10/secret-token/en.srt","lang":"eng"}}
                    ]}},
                  {{"url":"https://192.168.1.10/secret-token/ep.mkv","name":"LAN 1080p"}},
                  {{"infoHash":"deadbeef","name":"Torrent 1080p"}},
                  {{"externalUrl":"https://service.example.org/watch/1","name":"External"}},
                  {{"ytId":"abc123","name":"YouTube"}},
                  {{"url":"http://cdn.example.org/ep.mkv","name":"Plaintext"}},
                  "not an object"
                ]}}"#,
                base = server.base
            )),
        );
        // B: same playable URL as A's 720p (dedup) + own 1080p.
        server.addon("b", r#"[{"name":"stream","types":["movie","series"]}]"#);
        server.set(
            "/b/stream/series/tt0000010:1:2.json",
            Route::json(format!(
                r#"{{"streams":[
                  {{"url":"{base}/media/ep-720.mkv","name":"Fixture 720p copy"}},
                  {{"url":"{base}/media/ep-1080.mp4","name":"Fixture 1080p BluRay HEVC"}}
                ]}}"#,
                base = server.base
            )),
        );
        // C: metadata-only. D: stream but tt-prefixed only via string
        // form + disabled after install. E: idPrefix mismatch.
        server.addon("c", r#"["catalog","meta"]"#);
        server.addon("d", r#"["stream"]"#);
        server.set(
            "/e/manifest.json",
            Route::json(
                r#"{"id":"org.example.fixture-e","version":"1.0.0","name":"Fixture e",
                    "resources":[{"name":"stream","types":["movie"],"idPrefixes":["tmdb:"]}],
                    "types":["movie"],"catalogs":[]}"#,
            ),
        );

        let svc = service();
        for slug in ["a", "b", "c", "d", "e"] {
            svc.install_extension(&server.url(&format!("/{slug}")))
                .await
                .unwrap();
        }
        svc.set_extension_enabled("org.example.fixture-d", false)
            .unwrap();

        let library_key = MediaId::new("imdb", "tt0000010").unwrap();
        let result = svc
            .streams(
                &StreamRequest::new(MediaKind::Episode, "tt0000010:1:2")
                    .with_library_key(library_key.clone()),
            )
            .await
            .unwrap();

        // Identity preserved (SPI-14), episode ID queried as series.
        assert_eq!(result.requested_id, "tt0000010:1:2");
        assert_eq!(result.library_key, Some(library_key));
        assert!(server
            .paths()
            .iter()
            .any(|p| p == "/a/stream/series/tt0000010:1:2.json"));

        // Ranked playable only: 2160 > 1080 > 720, deduped.
        let names: Vec<&str> = result.streams.iter().map(|s| s.display_name()).collect();
        assert_eq!(names.len(), 3, "{names:?}");
        assert!(names[0].contains("2160p"), "{names:?}");
        assert!(names[1].contains("1080p"), "{names:?}");
        assert!(names[2].contains("720p"), "{names:?}");
        assert_eq!(result.duplicates_removed, 1);
        assert_eq!(result.streams[2].also_from, ["org.example.fixture-b"]);
        assert_eq!(result.streams[0].binge_group.as_deref(), Some("fixture-a"));
        assert_eq!(result.streams[0].seekability, Seekability::Unknown);

        // Badges: conservative hints + seek-unknown, never claimed.
        let labels: Vec<String> = result.streams[0].badges.iter().map(|b| b.label()).collect();
        for expected in [
            "2160p",
            "HDR10+",
            "Dolby Vision",
            "AV1",
            "Atmos",
            "MKV",
            "8.4 GB",
            "Seek unknown",
        ] {
            assert!(
                labels.iter().any(|l| l == expected),
                "{labels:?} missing {expected}"
            );
        }

        // Embedded subtitles gated: LAN one dropped, counted.
        assert_eq!(result.streams[0].embedded_subtitles.len(), 1);
        assert_eq!(result.streams[0].embedded_subtitles[0].lang, "eng");
        assert_eq!(result.streams[0].rejected_embedded_subtitles, 1);

        // Outcomes: every installed addon attributed.
        assert_eq!(result.outcomes.len(), 5);
        let outcome_of = |slug: &str| {
            result
                .outcomes
                .iter()
                .find(|o| o.addon_id == format!("org.example.fixture-{slug}"))
                .unwrap()
        };
        let a = outcome_of("a");
        assert_eq!(a.status, AddonOutcomeStatus::Ok);
        assert_eq!((a.returned, a.accepted), (8, 2));
        let reasons: Vec<(UnsupportedStreamReason, usize)> =
            a.unsupported.iter().map(|u| (u.reason, u.count)).collect();
        assert!(
            reasons.contains(&(UnsupportedStreamReason::EgressRefused, 2)),
            "{reasons:?}"
        );
        assert!(reasons.contains(&(UnsupportedStreamReason::Torrent, 1)));
        assert!(reasons.contains(&(UnsupportedStreamReason::ExternalLink, 1)));
        assert!(reasons.contains(&(UnsupportedStreamReason::YouTube, 1)));
        assert!(reasons.contains(&(UnsupportedStreamReason::MalformedEntry, 1)));
        assert_eq!(
            outcome_of("c").status,
            AddonOutcomeStatus::Unsupported(NotQueriedReason::NoResource)
        );
        assert_eq!(
            outcome_of("d").status,
            AddonOutcomeStatus::Unsupported(NotQueriedReason::Disabled)
        );
        assert_eq!(
            outcome_of("e").status,
            AddonOutcomeStatus::Unsupported(NotQueriedReason::KindOrIdNotSupported)
        );
        assert!(result.has_stream_addon());

        // No unsupported URL / token anywhere in Debug or outcomes.
        let debug = format!("{result:?}");
        assert!(!debug.contains("secret-token"), "{debug}");
        assert!(!debug.contains("192.168"), "{debug}");
        assert!(!debug.contains("service.example.org"), "{debug}");

        // Confirmed-local base available for the player gate.
        assert!(result
            .confirmed_local_base_for("org.example.fixture-a")
            .is_some());

        // Cache: second call is served without new requests.
        let hits = server.hits("/stream/");
        let cached = svc
            .streams(&StreamRequest::new(MediaKind::Episode, "tt0000010:1:2"))
            .await
            .unwrap();
        assert_eq!(server.hits("/stream/"), hits);
        assert!(cached
            .outcomes
            .iter()
            .filter(|o| o.queried)
            .all(|o| o.from_cache));
        assert_eq!(cached.streams.len(), 3);

        // Cache key is hashed (no plaintext episode ID) and uninstall
        // purges it via the per-addon prefix.
        let key = cache_key(
            "org.example.fixture-a",
            &Url::parse(&server.url("/a")).unwrap(),
            ResourceKind::Stream,
            "series",
            "series|tt0000010:1:2",
        );
        assert!(!key.contains("tt0000010"), "{key}");
        {
            let db = svc.lock_db().unwrap();
            assert!(db.get_cached_metadata(&key, now_secs()).unwrap().is_some());
        }
        svc.uninstall_extension("org.example.fixture-a").unwrap();
        {
            let db = svc.lock_db().unwrap();
            assert!(db.get_cached_metadata(&key, now_secs()).unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn timeout_http_invalid_empty_taxonomy_and_degradation() {
        let server = Server::start().await;
        server.addon("slow", r#"["stream"]"#);
        server.set(
            "/slow/stream/movie/tt0000001.json",
            Route::slow(r#"{"streams":[]}"#, Duration::from_secs(3)),
        );
        server.addon("broken", r#"["stream"]"#);
        server.set("/broken/stream/movie/tt0000001.json", Route::status(500));
        server.addon("junk", r#"["stream"]"#);
        server.set("/junk/stream/movie/tt0000001.json", Route::json("not json"));
        server.addon("shape", r#"["stream"]"#);
        server.set(
            "/shape/stream/movie/tt0000001.json",
            Route::json(r#"{"nope":[]}"#),
        );
        server.addon("empty", r#"["stream"]"#);
        server.set(
            "/empty/stream/movie/tt0000001.json",
            Route::json(r#"{"streams":[]}"#),
        );
        server.addon("fast", r#"["stream"]"#);
        server.set(
            "/fast/stream/movie/tt0000001.json",
            Route::json(format!(
                r#"{{"streams":[{{"url":"{}/media/film.mkv","name":"Fixture 1080p WEB-DL"}}]}}"#,
                server.base
            )),
        );

        let svc = MetadataService::with_config(
            Database::open_in_memory().unwrap(),
            MetadataServiceConfig {
                stream_timeout: Duration::from_millis(250),
                ..MetadataServiceConfig::default()
            },
        )
        .unwrap();
        for slug in ["slow", "broken", "junk", "shape", "empty", "fast"] {
            svc.install_extension(&server.url(&format!("/{slug}")))
                .await
                .unwrap();
        }
        let start = Instant::now();
        let result = svc
            .streams(&StreamRequest::new(MediaKind::Movie, "tt0000001"))
            .await
            .unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "slow addon held the screen"
        );
        assert_eq!(result.streams.len(), 1, "fast addon still delivers");
        let status_of = |slug: &str| {
            result
                .outcomes
                .iter()
                .find(|o| o.addon_id == format!("org.example.fixture-{slug}"))
                .unwrap()
                .status
        };
        assert_eq!(status_of("slow"), AddonOutcomeStatus::Timeout);
        assert_eq!(status_of("broken"), AddonOutcomeStatus::Http(500));
        assert_eq!(status_of("junk"), AddonOutcomeStatus::Invalid);
        assert_eq!(status_of("shape"), AddonOutcomeStatus::Invalid);
        assert_eq!(status_of("empty"), AddonOutcomeStatus::Empty);
        assert_eq!(status_of("fast"), AddonOutcomeStatus::Ok);
        assert_eq!(result.failures().count(), 4);
    }

    #[test]
    fn subtitle_threaded_fields_are_sanitized() {
        // Team 13b: live `SubEncoding` spellings pass, junk drops.
        for good in [
            "UTF-8",
            "CP1256",
            "GB18030",
            "Unknown|0",
            "MacRoman",
            " ASCII ",
        ] {
            assert_eq!(
                sanitize_subtitle_encoding(Some(good.into())).as_deref(),
                Some(good.trim()),
                "{good}"
            );
        }
        for bad in ["", "  ", "UTF 8", "x".repeat(33).as_str(), "CP1256\u{202e}"] {
            assert_eq!(
                sanitize_subtitle_encoding(Some(bad.into())),
                None,
                "{bad:?}"
            );
        }
        // Language normalization: variant preserved, `_` folded,
        // names kept for ranking canonicalization; blank/bulk/
        // bidi/numeric primaries become honest `und`.
        assert_eq!(normalize_lang(" ES_419 "), "es-419");
        assert_eq!(normalize_lang("pt-BR"), "pt-br");
        assert_eq!(normalize_lang("zh-Hant"), "zh-hant");
        assert_eq!(normalize_lang("English"), "english");
        for bad in [
            "",
            "  ",
            "ara\u{202e}evil",
            "ara--x",
            "-ara",
            "419",
            &"a".repeat(36),
        ] {
            assert_eq!(normalize_lang(bad), "und", "{bad:?}");
        }
        assert_eq!(sanitize_fps_milli(Some(23976)), Some(23976));
        assert_eq!(sanitize_fps_milli(Some(50000)), Some(50000));
        assert_eq!(sanitize_fps_milli(Some(0)), None);
        assert_eq!(sanitize_fps_milli(Some(999)), None);
        assert_eq!(sanitize_fps_milli(Some(u32::MAX)), None);
        assert_eq!(sanitize_fps_milli(None), None);
    }

    #[tokio::test]
    async fn subtitles_fan_out_dedup_gate_and_extras() {
        let server = Server::start().await;
        server.addon("a", r#"["subtitles"]"#);
        server.set(
            "/a/subtitles/movie/tt0000001/videoID=tt0000001&filename=film.mkv&videoSize=123.json",
            Route::json(format!(
                r#"{{"subtitles":[
                  {{"id":"1","url":"{base}/subs/en.srt","lang":"ENG","label":"English\u202e"}},
                  {{"id":"2","url":"{base}/subs/en-alt.srt","lang":"eng","label":"English (alt sync)"}},
                  {{"id":"3","url":"https://192.168.1.10/secret-token/es.srt","lang":"spa"}},
                  {{"id":"4","url":"{base}/subs/fr.srt","lang":"fra"}}
                ]}}"#,
                base = server.base
            )),
        );
        server.addon("b", r#"["subtitles"]"#);
        server.set(
            "/b/subtitles/movie/tt0000001/videoID=tt0000001&filename=film.mkv&videoSize=123.json",
            Route::json(format!(
                r#"{{"subtitles":[
                  {{"id":"9","url":"{base}/subs/en.srt","lang":"eng","SubEncoding":"CP1252","fpsMilli":23976,"movieReleaseName":"Film.2024.1080p.WEB-GRP","subtitleFileName":"Film.2024.en.SDH.srt"}},
                  {{"id":"10","url":"{base}/subs/de.srt","lang":"deu"}}
                ]}}"#,
                base = server.base
            )),
        );
        server.addon("metaonly", r#"["meta"]"#);

        let svc = service();
        for slug in ["a", "b", "metaonly"] {
            svc.install_extension(&server.url(&format!("/{slug}")))
                .await
                .unwrap();
        }
        let mut request = SubtitleRequest::new(MediaKind::Movie, "tt0000001");
        request.filename = Some("film.mkv".into());
        request.video_size = Some(123);
        let result = svc.subtitles(&request).await.unwrap();

        // Extras sent (SPI-13); same lang+URL deduped with
        // attribution; distinct same-language URL kept; LAN gated.
        assert!(server
            .paths()
            .iter()
            .any(|p| p.contains("filename=film.mkv")));
        // Team 13b: `videoID` extra always sent (protocol-literal
        // addons key off it, not the path id).
        assert!(server
            .paths()
            .iter()
            .any(|p| p.contains("videoID=tt0000001")));
        assert_eq!(result.duplicates_removed, 1);
        assert_eq!(result.languages(), ["deu", "eng", "fra"]);
        let eng: Vec<&ResolvedSubtitle> = result
            .subtitles
            .iter()
            .filter(|s| s.lang == "eng")
            .collect();
        assert_eq!(eng.len(), 2);
        assert_eq!(eng[0].also_from, ["org.example.fixture-b"]);
        // I-2: fan-out subtitle labels are bidi-sanitized too.
        assert_eq!(eng[0].label.as_deref(), Some("English"));
        // Team 13b: threaded fields survive resolution, absorbed
        // from the deduped twin that declared them.
        assert_eq!(eng[0].encoding.as_deref(), Some("CP1252"));
        assert_eq!(eng[0].fps_milli, Some(23976));
        assert_eq!(
            eng[0].release_name.as_deref(),
            Some("Film.2024.1080p.WEB-GRP")
        );
        assert_eq!(
            eng[0].subtitle_file_name.as_deref(),
            Some("Film.2024.en.SDH.srt")
        );
        let a = result
            .outcomes
            .iter()
            .find(|o| o.addon_id == "org.example.fixture-a")
            .unwrap();
        assert_eq!(a.accepted, 3);
        assert_eq!(a.unsupported_total(), 1);
        assert_eq!(
            result
                .outcomes
                .iter()
                .find(|o| o.addon_id == "org.example.fixture-metaonly")
                .unwrap()
                .status,
            AddonOutcomeStatus::Unsupported(NotQueriedReason::NoResource)
        );
        assert!(!format!("{result:?}").contains("secret-token"));
    }

    #[test]
    fn ranking_is_deterministic_and_badges_conservative() {
        // Same candidates in different arrival orders rank identically
        // (list/response order only breaks exact ties).
        let mk = |addon_order: usize, index: usize, name: &str| {
            let hints = parse_hints(Some(name), None);
            let mut badges = hints.badges;
            badges.push(StreamBadge::Seekability(Seekability::Unknown));
            (
                addon_order,
                index,
                ResolvedStream {
                    addon_id: format!("addon-{addon_order}"),
                    addon_name: "Fixture".into(),
                    also_from: Vec::new(),
                    name: Some(name.into()),
                    title: None,
                    description: None,
                    url: Url::parse(&format!(
                        "https://cdn.example.org/{addon_order}-{index}.mkv"
                    ))
                    .unwrap(),
                    resolution: hints.resolution,
                    badges,
                    seekability: Seekability::Unknown,
                    binge_group: None,
                    filename: None,
                    video_hash: None,
                    video_size: None,
                    not_web_ready: false,
                    proxy_headers: None,
                    embedded_subtitles: Vec::new(),
                    rejected_embedded_subtitles: 0,
                },
            )
        };
        let candidates = vec![
            mk(1, 0, "Fixture 1080p CAM"),
            mk(0, 1, "Fixture 720p WEB-DL"),
            mk(0, 0, "Fixture 1080p WEB-DL"),
            mk(1, 1, "Fixture 1080p BluRay"),
            mk(0, 2, "Fixture unknown quality"),
        ];
        let mut ranked = candidates.clone();
        ranked.sort_by_key(rank_key);
        let order: Vec<&str> = ranked
            .iter()
            .map(|c| c.2.name.as_deref().unwrap())
            .collect();
        assert_eq!(
            order,
            [
                "Fixture 1080p BluRay", // resolution, then quality
                "Fixture 1080p WEB-DL",
                "Fixture 720p WEB-DL",
                "Fixture unknown quality",
                "Fixture 1080p CAM", // camera copy last despite 1080p
            ]
        );
        let mut reversed = candidates;
        reversed.reverse();
        reversed.sort_by_key(rank_key);
        assert_eq!(
            reversed
                .iter()
                .map(|c| c.2.name.clone())
                .collect::<Vec<_>>(),
            ranked.iter().map(|c| c.2.name.clone()).collect::<Vec<_>>()
        );

        // Conservative parsing: lookalikes do not badge.
        let hints = parse_hints(Some("Fixture HDRip DVDRip 1080"), None);
        assert_eq!(hints.resolution, None);
        assert!(hints.badges.is_empty(), "{:?}", hints.badges);
        let hints = parse_hints(Some("Fixture 4K HDR HEVC DTS"), None);
        assert_eq!(hints.resolution, Some(2160));
        let labels: Vec<String> = hints.badges.iter().map(|b| b.label()).collect();
        assert_eq!(labels, ["4K", "HDR", "HEVC", "DTS"]);
    }

    #[tokio::test]
    async fn the_first_playable_answer_releases_the_caller_and_late_ones_are_kept() {
        let server = Server::start().await;
        for (slug, label, delay) in [
            ("camera", "Fixture 1080p CAM", 0),
            ("good", "Fixture 1080p WEB-DL", 200),
            ("late", "Fixture 2160p WEB-DL", 1_400),
        ] {
            server.addon(slug, r#"["stream"]"#);
            server.set(
                &format!("/{slug}/stream/movie/tt0000001.json"),
                Route::slow(
                    format!(
                        r#"{{"streams":[{{"url":"{}/media/{slug}.mkv","name":"{label}"}}]}}"#,
                        server.base
                    ),
                    Duration::from_millis(delay),
                ),
            );
        }
        let svc = service();
        for slug in ["camera", "good", "late"] {
            svc.install_extension(&server.url(&format!("/{slug}")))
                .await
                .unwrap();
        }
        let request = StreamRequest::new(MediaKind::Movie, "tt0000001");
        let start = Instant::now();
        let first = svc.streams_first(&request).await.unwrap();
        let waited = start.elapsed();
        assert!(
            waited >= Duration::from_millis(500) && waited < Duration::from_millis(1_200),
            "{waited:?}"
        );
        assert!(first.is_partial());
        assert!(first.streams[0].display_name().contains("WEB-DL"));

        // The second caller joins the request that is still running.
        let all = svc.streams(&request).await.unwrap();
        assert_eq!(all.streams.len(), 3);
        let asked = server.requests.lock().unwrap();
        let late = asked.iter().filter(|path| path.contains("/late/stream/"));
        assert_eq!(late.count(), 1);
    }

    #[tokio::test]
    async fn soft_deadline_returns_partial_with_pending_named() {
        // AGG-05 paint-early: a slow addon must not hold the
        // screen; the partial result names it Pending (not a
        // failure), and a later complete call recovers it.
        let server = Server::start().await;
        server.addon("slow", r#"["stream"]"#);
        server.set(
            "/slow/stream/movie/tt0000001.json",
            Route::slow(
                format!(
                    r#"{{"streams":[{{"url":"{}/media/slow.mkv","name":"Fixture 2160p WEB-DL"}}]}}"#,
                    server.base
                ),
                Duration::from_millis(1500),
            ),
        );
        server.addon("fast", r#"["stream"]"#);
        server.set(
            "/fast/stream/movie/tt0000001.json",
            Route::json(format!(
                r#"{{"streams":[{{"url":"{}/media/fast.mkv","name":"Fixture 720p WEB-DL"}}]}}"#,
                server.base
            )),
        );
        let svc = service();
        for slug in ["slow", "fast"] {
            svc.install_extension(&server.url(&format!("/{slug}")))
                .await
                .unwrap();
        }
        let request = StreamRequest::new(MediaKind::Movie, "tt0000001");
        let start = Instant::now();
        let partial = svc
            .streams_partial(&request, Duration::from_millis(300))
            .await
            .unwrap();
        assert!(
            start.elapsed() < Duration::from_millis(1200),
            "soft deadline held the screen: {:?}",
            start.elapsed()
        );
        assert!(partial.is_partial());
        assert_eq!(partial.streams.len(), 1, "fast addon paints early");
        assert!(partial.streams[0].display_name().contains("720p"));
        let pending: Vec<&str> = partial.pending().map(|o| o.addon_id.as_str()).collect();
        assert_eq!(pending, ["org.example.fixture-slow"]);
        assert_eq!(partial.failures().count(), 0, "pending is not a failure");

        // Recovery: the complete call returns both, slow ranked
        // first, nothing pending.
        let complete = svc.streams(&request).await.unwrap();
        assert!(!complete.is_partial());
        assert_eq!(complete.streams.len(), 2);
        assert!(complete.streams[0].display_name().contains("2160p"));
    }

    #[tokio::test]
    async fn cap_overflow_is_over_cap_not_malformed() {
        let server = Server::start().await;
        server.addon("many", r#"["stream"]"#);
        let entries: Vec<String> = (0..505)
            .map(|i| {
                format!(
                    r#"{{"url":"{}/media/m{i}.mkv","name":"Fixture {i} 720p"}}"#,
                    server.base
                )
            })
            .collect();
        server.set(
            "/many/stream/movie/tt0000001.json",
            Route::json(format!(r#"{{"streams":[{}]}}"#, entries.join(","))),
        );
        let svc = service();
        svc.install_extension(&server.url("/many")).await.unwrap();
        let result = svc
            .streams(&StreamRequest::new(MediaKind::Movie, "tt0000001"))
            .await
            .unwrap();
        assert_eq!(result.streams.len(), MAX_STREAMS_PER_ADDON);
        let outcome = &result.outcomes[0];
        assert_eq!(outcome.returned, 505);
        assert_eq!(
            outcome.unsupported,
            [UnsupportedCount {
                reason: UnsupportedStreamReason::OverCap,
                count: 5
            }]
        );
    }

    #[tokio::test]
    async fn no_addons_is_legibly_empty() {
        let svc = service();
        let result = svc
            .streams(&StreamRequest::new(MediaKind::Movie, "tt0000001"))
            .await
            .unwrap();
        assert!(result.is_empty());
        assert!(result.outcomes.is_empty());
        assert!(!result.has_stream_addon());
        assert!(svc
            .streams(&StreamRequest::new(MediaKind::Movie, "  "))
            .await
            .is_err());
    }
    #[tokio::test]
    async fn stream_deadline_covers_semaphore_queue() {
        // Deadline regression: with concurrency 1, two 400 ms addons
        // and a 500 ms timeout, the queued addon must report Timeout
        // and total latency stays near the deadline (previously the
        // clock started after permit acquisition: ~800 ms, no Timeout).
        let server = Server::start().await;
        for slug in ["s1", "s2"] {
            server.addon(slug, r#"["stream"]"#);
            server.set(
                &format!("/{slug}/stream/movie/tt0000001.json"),
                Route::slow(
                    format!(
                        r#"{{"streams":[{{"url":"{}/media/{slug}.mkv"}}]}}"#,
                        server.base
                    ),
                    Duration::from_millis(400),
                ),
            );
        }
        let svc = MetadataService::with_config(
            Database::open_in_memory().unwrap(),
            MetadataServiceConfig {
                max_concurrency: 1,
                stream_timeout: Duration::from_millis(500),
                stream_ttl: Duration::ZERO,
                ..MetadataServiceConfig::default()
            },
        )
        .unwrap();
        for slug in ["s1", "s2"] {
            svc.install_extension(&server.url(&format!("/{slug}")))
                .await
                .unwrap();
        }
        let started = Instant::now();
        let result = svc
            .streams(&StreamRequest::new(MediaKind::Movie, "tt0000001"))
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(750),
            "queueing ate the deadline: {:?}",
            started.elapsed()
        );
        assert_eq!(result.streams.len(), 1);
        assert_eq!(
            result
                .outcomes
                .iter()
                .filter(|o| o.status == AddonOutcomeStatus::Timeout)
                .count(),
            1
        );
    }
}
